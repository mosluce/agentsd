//! Loop hardening: a panicking tool and a provider that rejects the stored
//! history (spec agent-runtime「session 無法延續」: "或 provider 拒絕使用該歷史").

mod common;

use std::sync::{Arc, Mutex};

use agents_agent_loop::testing::{text_response, tool_use_response};
use agents_agent_loop::{RunResult, TOOL_PANICKED};
use agents_core::tool::ToolOutput;
use agents_model::ProviderError;
use common::*;
use serde_json::json;

#[tokio::test]
async fn panicking_tool_becomes_an_error_result_and_the_run_continues() {
    let h = Harness::new().await;
    let log: CallLog = Arc::new(Mutex::new(Vec::new()));
    let boom = RecordingTool::new("boom", &log, |_| -> ToolOutput {
        panic!("tool bug with details")
    })
    .arc();
    let mut sandboxed = RecordingTool::new("sboom", &log, |_| -> ToolOutput { panic!("again") });
    sandboxed.sandbox = true;
    let tools = vec![boom, sandboxed.arc()];
    h.provider.push_response(tool_use_response(&[
        ("t1", "boom", json!({})),
        ("t2", "sboom", json!({})),
    ]));
    h.provider.push_response(text_response("recovered"));
    let out = h.run("thread", "go", tools).await;
    assert_eq!(
        out.result,
        RunResult::Reply {
            text: "recovered".into(),
            incomplete: false
        }
    );
    let reqs = h.provider.requests();
    let results = last_tool_results(&reqs[1]);
    assert_eq!(results.len(), 2);
    for r in &results {
        assert_eq!(r["is_error"], true, "{r}");
        let text = serde_json::to_string(r).unwrap();
        assert!(text.contains(TOOL_PANICKED), "{text}");
        assert!(!text.contains("tool bug with details"), "{text}");
    }
    assert_history_valid(&h.history(out.conversation_id.unwrap()).await);
}

#[tokio::test]
async fn rejected_history_starts_a_new_conversation() {
    let h = Harness::new().await;
    h.provider.push_response(text_response("first"));
    let first = h.run("thread", "hello", vec![]).await;
    let old = first.conversation_id.unwrap();

    h.provider.push_error(
        ProviderError::InvalidRequest(
            "messages.1.content.0: Invalid `signature` in `thinking` block".into(),
        ),
        vec![],
    );
    h.provider.push_response(text_response("fresh"));
    let out = h.run("thread", "again", vec![]).await;
    assert_eq!(
        out.result,
        RunResult::Reply {
            text: "fresh".into(),
            incomplete: false
        }
    );
    assert!(out.context_lost);
    assert_ne!(out.conversation_id.unwrap(), old);
    let reqs = h.provider.requests();
    assert_eq!(reqs.last().unwrap().messages.len(), 1);
}

#[tokio::test]
async fn other_invalid_requests_stay_provider_errors() {
    let h = Harness::new().await;
    h.provider.push_error(
        ProviderError::InvalidRequest("max_tokens: too large".into()),
        vec![],
    );
    let out = h.run("thread", "hello", vec![]).await;
    assert!(matches!(
        out.result,
        RunResult::ProviderError(ProviderError::InvalidRequest(_))
    ));
    assert!(!out.context_lost);
    assert_eq!(h.provider.request_count(), 1);
}
