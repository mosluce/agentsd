//! Scripted fake [`ModelProvider`] for tests (feature `testing`).
//!
//! Responses are taken from a queue in order; every request is recorded.
//! A scripted "hang" never answers, and counts how often such a call was
//! dropped (to prove timeouts / cancellation abort the in-flight call).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use agents_model::{
    CreateOutcome, MessagesRequest, MessagesResponse, ModelProvider, ProviderError, ProviderKind,
    StopReason, Usage,
};
use async_trait::async_trait;
use serde_json::{Value, json};

enum Script {
    Outcome(CreateOutcome),
    Hang,
}

#[derive(Default)]
struct State {
    queue: VecDeque<Script>,
    requests: Vec<MessagesRequest>,
    dropped_hangs: usize,
}

/// Fake provider; clones share their script and recorded requests.
#[derive(Clone)]
pub struct FakeProvider {
    kind: ProviderKind,
    state: Arc<Mutex<State>>,
}

impl Default for FakeProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeProvider {
    /// A fake of the Anthropic provider.
    pub fn new() -> Self {
        Self::with_kind(ProviderKind::Anthropic)
    }

    pub fn with_kind(kind: ProviderKind) -> Self {
        Self {
            kind,
            state: Arc::default(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queue a raw outcome.
    pub fn push(&self, outcome: CreateOutcome) {
        self.state().queue.push_back(Script::Outcome(outcome));
    }

    /// Queue a successful response (one attempt with its usage).
    pub fn push_response(&self, response: MessagesResponse) {
        let usage = response.usage;
        self.push(CreateOutcome {
            result: Ok(response),
            attempts: vec![usage],
        });
    }

    /// Queue a failure after `attempts` metered attempts.
    pub fn push_error(&self, error: ProviderError, attempts: Vec<Usage>) {
        self.push(CreateOutcome {
            result: Err(error),
            attempts,
        });
    }

    /// Queue a call that never returns.
    pub fn push_hang(&self) {
        self.state().queue.push_back(Script::Hang);
    }

    /// Requests received so far, in order.
    pub fn requests(&self) -> Vec<MessagesRequest> {
        self.state().requests.clone()
    }

    pub fn request_count(&self) -> usize {
        self.state().requests.len()
    }

    /// Number of hanging calls whose future was dropped.
    pub fn dropped_hangs(&self) -> usize {
        self.state().dropped_hangs
    }

    /// Scripted outcomes not consumed yet.
    pub fn remaining(&self) -> usize {
        self.state().queue.len()
    }
}

struct DropCounter(Arc<Mutex<State>>);

impl Drop for DropCounter {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .dropped_hangs += 1;
    }
}

#[async_trait]
impl ModelProvider for FakeProvider {
    fn kind(&self) -> ProviderKind {
        self.kind
    }

    async fn create(&self, req: &MessagesRequest) -> CreateOutcome {
        let next = {
            let mut s = self.state();
            s.requests.push(req.clone());
            s.queue.pop_front()
        };
        match next {
            Some(Script::Outcome(o)) => o,
            Some(Script::Hang) => {
                let _guard = DropCounter(self.state.clone());
                std::future::pending::<()>().await;
                unreachable!("pending never completes")
            }
            None => CreateOutcome {
                result: Err(ProviderError::Other(
                    "fake provider: no scripted response".into(),
                )),
                attempts: vec![],
            },
        }
    }
}

/// Usage with the given input / output tokens.
pub fn usage(input_tokens: u64, output_tokens: u64) -> Usage {
    Usage {
        input_tokens,
        output_tokens,
        ..Usage::default()
    }
}

/// A response with raw `content` blocks and `stop` (usage 100 in / 10 out).
pub fn response(content: Vec<Value>, stop: StopReason) -> MessagesResponse {
    MessagesResponse {
        id: "msg_fake".into(),
        model: "claude-opus-5-5".into(),
        content,
        stop_reason: stop,
        usage: usage(100, 10),
        applied_edits: Vec::new(),
    }
}

/// An `end_turn` response with one text block.
pub fn text_response(text: &str) -> MessagesResponse {
    response(
        vec![json!({"type": "text", "text": text})],
        StopReason::EndTurn,
    )
}

/// A `tool_use` block.
pub fn tool_use(id: &str, name: &str, input: Value) -> Value {
    json!({"type": "tool_use", "id": id, "name": name, "input": input})
}

/// A `tool_use` response with the given calls `(id, name, input)`.
pub fn tool_use_response(calls: &[(&str, &str, Value)]) -> MessagesResponse {
    response(
        calls
            .iter()
            .map(|(id, name, input)| tool_use(id, name, input.clone()))
            .collect(),
        StopReason::ToolUse,
    )
}
