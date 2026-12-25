//! Run timeout and cancellation (spec agent-runtime 執行逾時, 執行失敗後的歷史;
//! task 6.4) with the fake provider and fake tool sandbox.

mod common;

use std::sync::Arc;
use std::time::Duration;

use agents_agent_loop::RunResult;
use agents_agent_loop::history::INTERRUPTED;
use agents_agent_loop::testing::{text_response, tool_use_response};
use agents_core::RunId;
use common::*;
use serde_json::json;

#[tokio::test]
async fn hanging_provider_times_out_and_call_is_dropped() {
    let mut h = Harness::new().await;
    h.limits.run_timeout = Duration::from_millis(300);
    h.provider.push_hang();
    let out = h.run("t", "hi", vec![]).await;
    assert_eq!(out.result, RunResult::TimedOut);
    assert_eq!(
        h.provider.dropped_hangs(),
        1,
        "in-flight call must be dropped"
    );
    assert_eq!(out.model_calls, 1);

    // The history stays continuable.
    h.limits.run_timeout = Duration::from_secs(30);
    h.provider.push_response(text_response("back"));
    let next = h.run("t", "again", vec![]).await;
    assert!(matches!(next.result, RunResult::Reply { .. }));
    let req = h.provider.requests().pop().unwrap();
    assert_eq!(
        req.messages.len(),
        1,
        "two user messages merge into one turn"
    );
}

#[tokio::test]
async fn timeout_during_tool_stops_sandbox_and_keeps_history_valid() {
    let mut h = Harness::new().await;
    h.limits.run_timeout = Duration::from_millis(500);
    h.sandbox.exec_delay = Some(Duration::from_secs(30));
    h.provider.push_response(tool_use_response(&[(
        "slow",
        "shell",
        json!({"command": "sleep 30"}),
    )]));
    let run_id = RunId::new();
    let out = h
        .agent_loop()
        .run(h.input_with(run_id, thread("t"), "build", vec![Arc::new(ShellTool)]))
        .await;
    assert_eq!(out.result, RunResult::TimedOut);
    // The container was started for the tool and stopped on timeout.
    assert_eq!(h.sandbox.started().len(), 1);
    assert_eq!(h.sandbox.stopped(), vec![run_id]);
    assert_eq!(h.sandbox.live_sessions(), 0);

    let history = h.history(out.conversation_id.unwrap()).await;
    assert_history_valid(&history);
    let last = &history.last().unwrap().content[0];
    assert_eq!(last["tool_use_id"], "slow");
    assert_eq!(last["content"], INTERRUPTED);

    // The model call that happened before the timeout is metered.
    let rows = h.usage_rows().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].run_id, run_id.to_string());

    // The next message runs normally.
    h.sandbox.exec_delay = None;
    h.limits.run_timeout = Duration::from_secs(30);
    h.provider
        .push_response(text_response("sorry, that took too long"));
    let next = h.run("t", "status?", vec![Arc::new(ShellTool)]).await;
    assert!(matches!(next.result, RunResult::Reply { .. }));
}

#[tokio::test]
async fn cancellation_stops_the_run() {
    let h = Harness::new().await;
    h.provider.push_response(tool_use_response(&[(
        "c",
        "shell",
        json!({"command": "true"}),
    )]));
    h.provider.push_hang();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let lp = h.agent_loop();
    let run = lp.run_until(h.input("t", "go", vec![Arc::new(ShellTool)]), async {
        let _ = rx.await;
    });
    let cancel = async {
        while h.provider.request_count() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tx.send(()).unwrap();
    };
    let (out, ()) = tokio::join!(run, cancel);
    assert_eq!(out.result, RunResult::Cancelled);
    assert_eq!(h.provider.dropped_hangs(), 1);
    assert_eq!(h.sandbox.live_sessions(), 0);
    assert_eq!(h.sandbox.stopped().len(), 1);
    assert_history_valid(&h.history(out.conversation_id.unwrap()).await);
}

#[tokio::test]
async fn sandbox_is_stopped_after_a_normal_run() {
    let h = Harness::new().await;
    h.provider.push_response(tool_use_response(&[(
        "1",
        "shell",
        json!({"command": "echo hi"}),
    )]));
    h.provider.push_response(text_response("done"));
    let out = h.run("t", "go", vec![Arc::new(ShellTool)]).await;
    assert!(matches!(out.result, RunResult::Reply { .. }));
    assert_eq!(h.sandbox.started().len(), 1);
    assert_eq!(h.sandbox.live_sessions(), 0);
    assert!(h.sandbox.dropped_without_stop().is_empty());
}

#[tokio::test]
async fn timeout_while_the_sandbox_is_starting_stops_it_before_run_returns() {
    let mut h = Harness::new().await;
    h.limits.run_timeout = Duration::from_millis(200);
    h.sandbox.start_delay = Some(Duration::from_millis(600));
    h.provider.push_response(tool_use_response(&[(
        "s",
        "shell",
        json!({"command": "true"}),
    )]));
    let run_id = RunId::new();
    let out = h
        .agent_loop()
        .run(h.input_with(run_id, thread("t"), "go", vec![Arc::new(ShellTool)]))
        .await;
    assert_eq!(out.result, RunResult::TimedOut);
    // The start was in flight at the timeout: it was awaited and its
    // session stopped, not dropped to be cleaned up later.
    assert_eq!(h.sandbox.started().len(), 1);
    assert_eq!(h.sandbox.stopped(), vec![run_id]);
    assert!(h.sandbox.dropped_without_stop().is_empty());
    assert_eq!(h.sandbox.live_sessions(), 0);
    assert!(h.sandbox.execs().is_empty());
    assert_history_valid(&h.history(out.conversation_id.unwrap()).await);
}

#[tokio::test]
async fn cancellation_while_the_sandbox_is_starting_stops_it_before_run_returns() {
    let mut h = Harness::new().await;
    h.sandbox.start_delay = Some(Duration::from_millis(600));
    h.provider.push_response(tool_use_response(&[(
        "s",
        "shell",
        json!({"command": "true"}),
    )]));
    let run_id = RunId::new();
    let out = h
        .agent_loop()
        .run_until(
            h.input_with(run_id, thread("t"), "go", vec![Arc::new(ShellTool)]),
            tokio::time::sleep(Duration::from_millis(200)),
        )
        .await;
    assert_eq!(out.result, RunResult::Cancelled);
    assert_eq!(h.sandbox.started().len(), 1);
    assert_eq!(h.sandbox.stopped(), vec![run_id]);
    assert_eq!(h.sandbox.live_sessions(), 0);
}
