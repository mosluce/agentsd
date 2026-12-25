//! Multi-tenancy 4.3 / 4.4 at the loop level: the budget guard is consulted
//! before every model call and told every metered cost; a model outside the
//! catalog or the price table is never called.

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use agents_agent_loop::testing::{response, text_response};
use agents_agent_loop::{BudgetGuard, RunResult};
use agents_core::AgentSpec;
use agents_core::tool::ToolOutput;
use agents_model::StopReason;
use async_trait::async_trait;
use common::*;
use serde_json::{Value, json};

mod common;

/// Allows calls while the recorded spend is below `limit` micro-USD.
struct Limit {
    limit: u64,
    spent: AtomicU64,
    checks: AtomicU64,
}

impl Limit {
    fn new(limit: u64) -> Arc<Self> {
        Arc::new(Self {
            limit,
            spent: AtomicU64::new(0),
            checks: AtomicU64::new(0),
        })
    }
}

#[async_trait]
impl BudgetGuard for Limit {
    async fn allows(&self, _agent: &AgentSpec) -> bool {
        self.checks.fetch_add(1, Ordering::SeqCst);
        self.spent.load(Ordering::SeqCst) < self.limit
    }

    async fn recorded(&self, _agent: &AgentSpec, cost_micros: u64) {
        self.spent.fetch_add(cost_micros, Ordering::SeqCst);
    }
}

/// A tool-use response that also carries some text.
fn tool_round(id: &str, text: &str) -> agents_model::MessagesResponse {
    response(
        vec![
            json!({"type": "text", "text": text}),
            json!({"type": "tool_use", "id": id, "name": "lookup", "input": {"arg": "x"}}),
        ],
        StopReason::ToolUse,
    )
}

fn lookup() -> (Arc<dyn agents_core::tool::Tool>, CallLog) {
    let log: CallLog = Arc::new(Mutex::new(Vec::new()));
    let tool = RecordingTool::new("lookup", &log, |_: &Value| ToolOutput::ok("found")).arc();
    (tool, log)
}

#[tokio::test]
async fn exhausted_budget_blocks_the_first_call() {
    let h = Harness::new().await;
    h.provider.push_response(text_response("never"));
    let guard = Limit::new(0);
    let out = h
        .agent_loop()
        .with_budget(guard.clone())
        .run(h.input("q0", "hi", vec![]))
        .await;
    assert_eq!(
        out.result,
        RunResult::QuotaExhausted {
            text: String::new()
        }
    );
    assert_eq!(out.model_calls, 0);
    assert_eq!(h.provider.request_count(), 0);
    assert!(h.usage_rows().await.is_empty());
    assert!(h.sandbox.started().is_empty());
}

#[tokio::test]
async fn crossing_the_quota_mid_run_stops_further_calls() {
    let h = Harness::new().await;
    // Each response costs 100 in * 4 + 10 out * 20 = 600 micro-USD.
    h.provider.push_response(tool_round("t1", "looking"));
    h.provider.push_response(tool_round("t2", "still looking"));
    h.provider
        .push_response(tool_round("t3", "must not happen"));
    let guard = Limit::new(1200);
    let (tool, log) = lookup();
    let out = h
        .agent_loop()
        .with_budget(guard.clone())
        .run(h.input("q1", "find it", vec![tool]))
        .await;
    // The second call brings the spend to exactly the quota: no third call.
    assert_eq!(
        out.result,
        RunResult::QuotaExhausted {
            text: "still looking".into()
        }
    );
    assert_eq!(out.model_calls, 2);
    assert_eq!(h.provider.request_count(), 2);
    assert_eq!(h.provider.remaining(), 1);
    assert_eq!(guard.spent.load(Ordering::SeqCst), 1200);
    assert_eq!(
        guard.checks.load(Ordering::SeqCst),
        3,
        "checked before every call"
    );
    // Both requested tool calls ran and were answered; usage rows match.
    assert_eq!(log.lock().unwrap().len(), 2);
    assert_eq!(h.usage_rows().await.len(), 2);
    // The history stays usable: the next run (with budget again) continues.
    let history = h.history(out.conversation_id.unwrap()).await;
    assert_eq!(
        history.last().unwrap().role,
        agents_store::MessageRole::User
    );
    h.provider.push_response(text_response("done"));
    let next = h.agent_loop().run(h.input("q1", "go on", vec![])).await;
    assert!(next.result.is_success(), "{:?}", next.result);
}

#[tokio::test]
async fn every_metered_attempt_is_reported_to_the_guard() {
    let h = Harness::new().await;
    let mut resp = text_response("ok");
    resp.usage = agents_agent_loop::testing::usage(1000, 0);
    h.provider.push(agents_model::CreateOutcome {
        result: Ok(resp),
        attempts: vec![
            agents_agent_loop::testing::usage(500, 0),
            agents_agent_loop::testing::usage(1000, 0),
        ],
    });
    let guard = Limit::new(u64::MAX);
    let out = h
        .agent_loop()
        .with_budget(guard.clone())
        .run(h.input("q2", "hi", vec![]))
        .await;
    assert!(out.result.is_success());
    // 1500 input tokens at 4 USD / MTok.
    assert_eq!(guard.spent.load(Ordering::SeqCst), 6000);
}

#[tokio::test]
async fn unknown_model_is_not_called_and_not_metered() {
    let mut h = Harness::new().await;
    h.agent.model = "claude-opus-9".into();
    h.provider.push_response(text_response("never"));
    let out = h.run("m", "hi", vec![]).await;
    assert_eq!(
        out.result,
        RunResult::ModelUnavailable {
            model: "claude-opus-9".into()
        }
    );
    assert_eq!(out.conversation_id, None, "nothing was stored");
    assert_eq!(h.provider.request_count(), 0);
    assert!(h.usage_rows().await.is_empty());
    assert!(h.sandbox.started().is_empty());
}
