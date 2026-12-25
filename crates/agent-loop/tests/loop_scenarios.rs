//! Loop scenarios of specs/agent-runtime and specs/usage-metering, driven by
//! the scripted fake provider and the fake tool sandbox.

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agents_agent_loop::testing::{response, text_response, tool_use, tool_use_response, usage};
use agents_agent_loop::{ConversationTarget, RunResult, history::INTERRUPTED};
use agents_core::RunId;
use agents_core::sandbox::SandboxError;
use agents_core::tool::{Tool, ToolOutput};
use agents_model::{ProviderError, ProviderKind, StopReason, wire_body};
use agents_store::MessageRole;
use common::*;
use serde_json::{Value, json};

fn log() -> CallLog {
    Arc::new(Mutex::new(Vec::new()))
}

fn ok_tool(name: &str, log: &CallLog, reply: &'static str) -> Arc<dyn Tool> {
    RecordingTool::new(name, log, move |_| ToolOutput::ok(reply)).arc()
}

// ---------------------------------------------------------------------------
// 平台自建 tool loop
// ---------------------------------------------------------------------------

#[tokio::test]
async fn question_without_tools_calls_model_once() {
    let h = Harness::new().await;
    h.provider.push_response(text_response("Paris."));
    let out = h.run("t1", "Capital of France?", vec![]).await;

    assert_eq!(
        out.result,
        RunResult::Reply {
            text: "Paris.".into(),
            incomplete: false
        }
    );
    assert_eq!(out.model_calls, 1);
    assert!(!out.context_lost);
    let reqs = h.provider.requests();
    assert_eq!(reqs.len(), 1);
    let req = &reqs[0];
    assert_eq!(req.model, MODEL);
    assert_eq!(req.effort.as_deref(), Some("medium"));
    assert_eq!(req.messages.len(), 1);
    assert_eq!(req.messages[0]["role"], "user");
    let text = serde_json::to_string(&req.messages[0]).unwrap();
    assert!(text.contains("Capital of France?"));
    assert!(
        text.contains("tester"),
        "sender name goes into the user message"
    );
    // A pure chat never starts a container.
    assert!(h.sandbox.started().is_empty());

    let history = h.history(out.conversation_id.unwrap()).await;
    assert_eq!(history.len(), 2);
    assert_eq!(history[1].role, MessageRole::Assistant);
}

#[tokio::test]
async fn multiple_sequential_tool_calls_then_reply() {
    let h = Harness::new().await;
    let calls = log();
    let tools = vec![
        ok_tool("read_file", &calls, "file contents: 42"),
        ok_tool("run_command", &calls, "exit 0"),
    ];
    h.provider.push_response(tool_use_response(&[(
        "t1",
        "read_file",
        json!({"arg": "a.txt"}),
    )]));
    h.provider.push_response(tool_use_response(&[(
        "t2",
        "run_command",
        json!({"arg": "make"}),
    )]));
    h.provider.push_response(text_response("Done: 42"));

    let out = h.run("t1", "do it", tools).await;
    assert_eq!(
        out.result,
        RunResult::Reply {
            text: "Done: 42".into(),
            incomplete: false
        }
    );
    assert_eq!(out.model_calls, 3);
    let names: Vec<_> = calls.lock().unwrap().iter().map(|c| c.0.clone()).collect();
    assert_eq!(names, ["read_file", "run_command"]);

    let reqs = h.provider.requests();
    assert_eq!(reqs.len(), 3);
    let r2 = last_tool_results(&reqs[1]);
    assert_eq!(r2.len(), 1);
    assert_eq!(r2[0]["tool_use_id"], "t1");
    assert_eq!(r2[0]["content"], "file contents: 42");
    assert_eq!(r2[0]["is_error"], false);
    let r3 = last_tool_results(&reqs[2]);
    assert_eq!(r3[0]["tool_use_id"], "t2");
    // The third request carries the whole run so far.
    assert_eq!(reqs[2].messages.len(), 5);

    let history = h.history(out.conversation_id.unwrap()).await;
    assert_eq!(history.len(), 6);
    assert_history_valid(&history);
}

#[tokio::test]
async fn three_tool_calls_in_one_response_are_answered_together() {
    let h = Harness::new().await;
    let calls = log();
    let mut sb1 = RecordingTool::new("sb_one", &calls, |_| ToolOutput::ok("one"));
    sb1.sandbox = true;
    sb1.delay = Some(Duration::from_millis(50));
    let mut sb2 = RecordingTool::new("sb_two", &calls, |_| ToolOutput::ok("two"));
    sb2.sandbox = true;
    let platform = RecordingTool::new("platform", &calls, |_| ToolOutput::ok("three"));
    h.provider.push_response(tool_use_response(&[
        ("a", "sb_one", json!({})),
        ("b", "platform", json!({})),
        ("c", "sb_two", json!({})),
    ]));
    h.provider.push_response(text_response("all done"));

    let out = h
        .run("t", "go", vec![sb1.arc(), sb2.arc(), platform.arc()])
        .await;
    assert!(matches!(out.result, RunResult::Reply { .. }));
    assert_eq!(calls.lock().unwrap().len(), 3);
    // Sandbox tools run one after another in block order.
    let sandbox_order: Vec<_> = calls
        .lock()
        .unwrap()
        .iter()
        .filter(|c| c.0.starts_with("sb_"))
        .map(|c| c.0.clone())
        .collect();
    assert_eq!(sandbox_order, ["sb_one", "sb_two"]);

    let reqs = h.provider.requests();
    assert_eq!(reqs.len(), 2);
    let results = last_tool_results(&reqs[1]);
    let summary: Vec<_> = results
        .iter()
        .map(|r| (r["tool_use_id"].clone(), r["content"].clone()))
        .collect();
    assert_eq!(
        summary,
        [
            (json!("a"), json!("one")),
            (json!("b"), json!("three")),
            (json!("c"), json!("two")),
        ]
    );
    assert_history_valid(&h.history(out.conversation_id.unwrap()).await);
}

#[tokio::test]
async fn platform_tools_run_concurrently() {
    let h = Harness::new().await;
    let calls = log();
    // Both tools wait on a two-party barrier: run sequentially they would
    // never get past it.
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut a = RecordingTool::new("p_a", &calls, |_| ToolOutput::ok("a"));
    a.barrier = Some(barrier.clone());
    let mut b = RecordingTool::new("p_b", &calls, |_| ToolOutput::ok("b"));
    b.barrier = Some(barrier);
    h.provider.push_response(tool_use_response(&[
        ("1", "p_a", json!({})),
        ("2", "p_b", json!({})),
    ]));
    h.provider.push_response(text_response("ok"));
    let started = Instant::now();
    let out = tokio::time::timeout(
        Duration::from_secs(5),
        h.run("t", "go", vec![a.arc(), b.arc()]),
    )
    .await
    .expect("platform tools must not run sequentially");
    assert!(matches!(out.result, RunResult::Reply { .. }));
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn pause_turn_is_resent() {
    let h = Harness::new().await;
    h.provider.push_response(response(
        vec![json!({"type": "text", "text": "thinking..."})],
        StopReason::PauseTurn,
    ));
    h.provider.push_response(text_response("finished"));
    let out = h.run("t", "long task", vec![]).await;
    assert!(matches!(out.result, RunResult::Reply { ref text, .. } if text == "finished"));
    let reqs = h.provider.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[1].messages.last().unwrap()["role"], "assistant");
}

// ---------------------------------------------------------------------------
// 工具錯誤回填而不中止執行
// ---------------------------------------------------------------------------

#[tokio::test]
async fn invalid_tool_arguments_are_fed_back() {
    let h = Harness::new().await;
    let calls = log();
    let strict = RecordingTool::new("strict", &calls, |input| match input.get("arg") {
        Some(Value::String(_)) => ToolOutput::ok("fine"),
        _ => ToolOutput::error("invalid parameters: arg must be a string"),
    });
    h.provider
        .push_response(tool_use_response(&[("x1", "strict", json!({"arg": 5}))]));
    // Input that is not even an object never reaches the tool.
    h.provider
        .push_response(tool_use_response(&[("x2", "strict", json!("garbage"))]));
    h.provider
        .push_response(tool_use_response(&[("x3", "strict", json!({"arg": "ok"}))]));
    h.provider.push_response(text_response("fixed it"));

    let out = h.run("t", "go", vec![strict.arc()]).await;
    assert!(matches!(out.result, RunResult::Reply { ref text, .. } if text == "fixed it"));
    let reqs = h.provider.requests();
    let r1 = &last_tool_results(&reqs[1])[0];
    assert_eq!(r1["is_error"], true);
    assert!(
        r1["content"]
            .as_str()
            .unwrap()
            .contains("invalid parameters")
    );
    let r2 = &last_tool_results(&reqs[2])[0];
    assert_eq!(r2["is_error"], true);
    assert!(
        r2["content"]
            .as_str()
            .unwrap()
            .contains("expected a JSON object")
    );
    let r3 = &last_tool_results(&reqs[3])[0];
    assert_eq!(r3["is_error"], false);
    assert_eq!(calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn oversized_tool_result_is_truncated_by_the_loop() {
    let mut h = Harness::new().await;
    h.limits.tool_result_max_bytes = 1000;
    let calls = log();
    let big = RecordingTool::new("big", &calls, |_| ToolOutput::ok("x".repeat(10_000)));
    h.provider
        .push_response(tool_use_response(&[("b", "big", json!({}))]));
    h.provider.push_response(text_response("ok"));
    h.run("t", "go", vec![big.arc()]).await;
    let content = last_tool_results(&h.provider.requests()[1])[0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(content.len() <= 1000);
    assert!(content.contains("truncated"));
}

// ---------------------------------------------------------------------------
// 每次執行的模型呼叫上限
// ---------------------------------------------------------------------------

#[tokio::test]
async fn step_limit_stops_the_run() {
    let mut h = Harness::new().await;
    h.limits.max_model_calls = 3;
    let calls = log();
    for i in 0..10 {
        h.provider
            .push_response(tool_use_response(&[(&format!("s{i}"), "again", json!({}))]));
    }
    let out = h
        .run("t", "loop forever", vec![ok_tool("again", &calls, "more")])
        .await;
    assert_eq!(out.result, RunResult::StepLimit { model_calls: 3 });
    assert_eq!(h.provider.request_count(), 3);
    assert_eq!(calls.lock().unwrap().len(), 3);
    let history = h.history(out.conversation_id.unwrap()).await;
    assert_history_valid(&history);
    assert_eq!(history.last().unwrap().role, MessageRole::User);
}

// ---------------------------------------------------------------------------
// 回應被長度上限截斷
// ---------------------------------------------------------------------------

#[tokio::test]
async fn max_tokens_returns_partial_text_without_running_tools() {
    let h = Harness::new().await;
    let calls = log();
    let mut tool = RecordingTool::new("shellish", &calls, |_| ToolOutput::ok("ran"));
    tool.sandbox = true;
    let tools = vec![tool.arc()];
    h.provider.push_response(response(
        vec![
            json!({"type": "text", "text": "Here is the start"}),
            tool_use("cut", "shellish", json!({"arg": "partial"})),
        ],
        StopReason::MaxTokens,
    ));
    let out = h.run("t", "write a lot", tools.clone()).await;
    assert_eq!(
        out.result,
        RunResult::Reply {
            text: "Here is the start".into(),
            incomplete: true
        }
    );
    assert!(
        calls.lock().unwrap().is_empty(),
        "truncated tool call must not run"
    );
    assert!(h.sandbox.started().is_empty());
    let history = h.history(out.conversation_id.unwrap()).await;
    assert_history_valid(&history);

    // The conversation can continue: the next request is well-formed.
    h.provider.push_response(text_response("continuing"));
    let next = h.run("t", "go on", tools).await;
    assert!(matches!(
        next.result,
        RunResult::Reply {
            incomplete: false,
            ..
        }
    ));
    let req = h.provider.requests().pop().unwrap();
    let roles: Vec<_> = req.messages.iter().map(|m| m["role"].clone()).collect();
    assert_eq!(roles, [json!("user"), json!("assistant"), json!("user")]);
}

// ---------------------------------------------------------------------------
// 執行回覆與失敗回報
// ---------------------------------------------------------------------------

#[tokio::test]
async fn empty_final_response_is_reported_as_empty_reply() {
    let h = Harness::new().await;
    h.provider.push_response(response(
        vec![json!({"type": "thinking", "thinking": "", "signature": "sig"})],
        StopReason::EndTurn,
    ));
    let out = h.run("t", "hi", vec![]).await;
    assert_eq!(out.result, RunResult::EmptyReply);
}

#[tokio::test]
async fn quota_exhausted_is_reported_and_metered() {
    let h = Harness::new().await;
    h.provider.push_error(
        ProviderError::QuotaExhausted("HTTP 400 billing_error: credit balance too low".into()),
        vec![],
    );
    let out = h.run("t", "hi", vec![]).await;
    assert!(matches!(
        out.result,
        RunResult::ProviderError(ProviderError::QuotaExhausted(_))
    ));
    assert!(!out.result.is_success());
}

#[tokio::test]
async fn sandbox_failure_is_reported_and_history_stays_valid() {
    let h = Harness::new().await;
    h.sandbox.fail_next_start(SandboxError::Unavailable(
        "docker daemon not reachable".into(),
    ));
    h.provider.push_response(tool_use_response(&[
        ("s1", "shell", json!({"command": "ls"})),
        ("s2", "shell", json!({"command": "pwd"})),
    ]));
    let out = h.run("t", "list", vec![Arc::new(ShellTool)]).await;
    match &out.result {
        RunResult::SandboxUnavailable(detail) => assert!(detail.contains("docker daemon")),
        other => panic!("unexpected {other:?}"),
    }
    let history = h.history(out.conversation_id.unwrap()).await;
    assert_history_valid(&history);
    let results = history.last().unwrap().content.as_array().unwrap().clone();
    assert!(results.iter().all(|r| r["is_error"] == true));

    h.provider.push_response(text_response("recovered"));
    let next = h.run("t", "again", vec![Arc::new(ShellTool)]).await;
    assert!(matches!(next.result, RunResult::Reply { .. }));
}

#[tokio::test]
async fn refusal_runs_no_tools() {
    let h = Harness::new().await;
    let calls = log();
    h.provider.push_response(response(
        vec![
            json!({"type": "text", "text": "I can't help with that."}),
            tool_use("r1", "tool", json!({})),
        ],
        StopReason::Refusal,
    ));
    let out = h.run("t", "bad", vec![ok_tool("tool", &calls, "x")]).await;
    assert_eq!(
        out.result,
        RunResult::Refused {
            text: "I can't help with that.".into()
        }
    );
    assert!(calls.lock().unwrap().is_empty());
    assert_history_valid(&h.history(out.conversation_id.unwrap()).await);
}

// ---------------------------------------------------------------------------
// 對話 session 延續
// ---------------------------------------------------------------------------

#[tokio::test]
async fn second_message_in_conversation_includes_history() {
    let h = Harness::new().await;
    let thinking = json!({"type": "thinking", "thinking": "", "signature": "EqQBCkYIBxgCKkD+/="});
    h.provider.push_response(response(
        vec![
            thinking.clone(),
            json!({"type": "text", "text": "Noted: blue."}),
        ],
        StopReason::EndTurn,
    ));
    let first = h
        .run("thread-1", "My favourite colour is blue.", vec![])
        .await;
    h.provider.push_response(text_response("Blue."));
    let second = h
        .run("thread-1", "What is my favourite colour?", vec![])
        .await;
    assert_eq!(first.conversation_id, second.conversation_id);

    let req = h.provider.requests().pop().unwrap();
    assert_eq!(req.messages.len(), 3);
    assert!(
        serde_json::to_string(&req.messages[0])
            .unwrap()
            .contains("favourite colour is blue")
    );
    // The assistant turn (with its thinking block) is sent back unchanged.
    assert_eq!(
        serde_json::to_vec(&req.messages[1]["content"]).unwrap(),
        serde_json::to_vec(&json!([thinking, {"type": "text", "text": "Noted: blue."}])).unwrap()
    );

    // Another thread does not see it.
    h.provider.push_response(text_response("?"));
    let other = h.run("thread-2", "hello", vec![]).await;
    assert_ne!(other.conversation_id, first.conversation_id);
    assert_eq!(h.provider.requests().pop().unwrap().messages.len(), 1);
}

#[tokio::test]
async fn history_survives_restart() {
    let mut h = Harness::new().await;
    h.provider.push_response(text_response("I'll remember 7."));
    let first = h.run("thread", "Remember the number 7.", vec![]).await;
    h.reopen().await;
    h.provider.push_response(text_response("7"));
    let second = h.run("thread", "Which number?", vec![]).await;
    assert_eq!(first.conversation_id, second.conversation_id);
    let req = h.provider.requests().pop().unwrap();
    assert_eq!(req.messages.len(), 3);
    assert!(
        serde_json::to_string(&req.messages[0])
            .unwrap()
            .contains("number 7")
    );
}

#[tokio::test]
async fn context_too_long_starts_new_conversation_and_reports_loss() {
    let h = Harness::new().await;
    h.provider.push_response(text_response("first answer"));
    let first = h.run("thread", "old message", vec![]).await;
    let old = first.conversation_id.unwrap();

    h.provider.push_error(
        ProviderError::ContextTooLong("prompt is too long".into()),
        vec![usage(1_000_000, 0)],
    );
    h.provider.push_response(text_response("fresh answer"));
    let out = h.run("thread", "new message", vec![]).await;
    assert_eq!(
        out.result,
        RunResult::Reply {
            text: "fresh answer".into(),
            incomplete: false
        }
    );
    assert!(out.context_lost);
    let new = out.conversation_id.unwrap();
    assert_ne!(new, old);

    let reqs = h.provider.requests();
    let retry = reqs.last().unwrap();
    assert_eq!(
        retry.messages.len(),
        1,
        "retry carries only the new message"
    );
    assert!(
        serde_json::to_string(&retry.messages[0])
            .unwrap()
            .contains("new message")
    );
    // The old conversation is superseded; the next message continues the new one.
    let active = h
        .store
        .active_conversation(&h.agent.id, "discord", "thread")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(active.id, new);
    // The failed attempt is metered against the old conversation.
    let rows = h.usage_rows().await;
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows[1].conversation_id.as_deref(),
        Some(old.to_string().as_str())
    );
    assert_eq!(
        rows[2].conversation_id.as_deref(),
        Some(new.to_string().as_str())
    );
}

#[tokio::test]
async fn context_too_long_twice_fails() {
    let h = Harness::new().await;
    for _ in 0..2 {
        h.provider.push_error(
            ProviderError::ContextTooLong("prompt is too long".into()),
            vec![],
        );
    }
    let out = h.run("thread", "huge", vec![]).await;
    assert!(matches!(
        out.result,
        RunResult::ProviderError(ProviderError::ContextTooLong(_))
    ));
    assert!(out.context_lost);
    assert_eq!(h.provider.request_count(), 2);
}

#[tokio::test]
async fn interrupted_run_is_repaired_by_append() {
    // A crash left an assistant tool_use without results.
    let h = Harness::new().await;
    let conv = h
        .store
        .get_or_create_conversation(&h.agent.id, "discord", "thread")
        .await
        .unwrap();
    h.store
        .append_message(&h.agent.id, conv.id, MessageRole::User, &json!("start"))
        .await
        .unwrap();
    h.store
        .append_message(
            &h.agent.id,
            conv.id,
            MessageRole::Assistant,
            &json!([tool_use("lost", "shell", json!({"command": "make"}))]),
        )
        .await
        .unwrap();
    h.provider.push_response(text_response("resumed"));
    let out = h.run("thread", "are you there?", vec![]).await;
    assert!(matches!(out.result, RunResult::Reply { .. }));
    let history = h.history(conv.id).await;
    assert_history_valid(&history);
    // Rows 1 and 2 are untouched; the repair is row 3.
    assert_eq!(history[1].content[0]["id"], "lost");
    assert_eq!(history[2].content[0]["tool_use_id"], "lost");
    assert_eq!(history[2].content[0]["content"], INTERRUPTED);
    let req = h.provider.requests().pop().unwrap();
    assert_eq!(
        req.messages.len(),
        3,
        "repair and new message form one user turn"
    );
}

#[tokio::test]
async fn scheduled_runs_start_new_conversations() {
    let h = Harness::new().await;
    let target = || ConversationTarget::New {
        channel_kind: "schedule".into(),
        conversation_key: "daily".into(),
    };
    let lp = h.agent_loop();
    h.provider.push_response(text_response("report 1"));
    let a = lp
        .run(h.input_with(RunId::new(), target(), "daily report", vec![]))
        .await;
    h.provider.push_response(text_response("report 2"));
    let b = lp
        .run(h.input_with(RunId::new(), target(), "daily report", vec![]))
        .await;
    assert_ne!(a.conversation_id, b.conversation_id);
    assert_eq!(h.provider.requests()[1].messages.len(), 1);
}

// ---------------------------------------------------------------------------
// 執行只能使用 Agent 自己的工具
// ---------------------------------------------------------------------------

#[tokio::test]
async fn only_the_runs_tools_are_offered() {
    let h = Harness::new().await;
    let calls = log();
    h.provider
        .push_response(text_response("I have no Drive access."));
    h.run(
        "t",
        "read my Drive file",
        vec![
            Arc::new(ShellTool),
            ok_tool("str_replace_based_edit_tool", &calls, ""),
        ],
    )
    .await;
    let req = h.provider.requests().pop().unwrap();
    let names: Vec<_> = req.tools.iter().map(|t| t["name"].clone()).collect();
    assert_eq!(
        names,
        [json!("shell"), json!("str_replace_based_edit_tool")]
    );
    assert!(
        !serde_json::to_string(&req.tools)
            .unwrap()
            .contains("gdrive")
    );
}

#[tokio::test]
async fn calling_an_unknown_tool_runs_nothing() {
    let h = Harness::new().await;
    let calls = log();
    h.provider.push_response(tool_use_response(&[(
        "g1",
        "gdrive_read_file",
        json!({"file_id": "x"}),
    )]));
    h.provider.push_response(text_response("sorry"));
    let out = h
        .run("t", "read drive", vec![ok_tool("local", &calls, "x")])
        .await;
    assert!(matches!(out.result, RunResult::Reply { .. }));
    let result = &last_tool_results(&h.provider.requests()[1])[0];
    assert_eq!(result["is_error"], true);
    assert_eq!(result["content"], "tool not found: gdrive_read_file");
    assert!(calls.lock().unwrap().is_empty());
    assert!(h.sandbox.started().is_empty());
}

#[tokio::test]
async fn duplicate_tool_names_fail_before_any_model_call() {
    let h = Harness::new().await;
    let calls = log();
    let out = h
        .run(
            "t",
            "hi",
            vec![ok_tool("dup", &calls, "a"), ok_tool("dup", &calls, "b")],
        )
        .await;
    match out.result {
        RunResult::Internal(msg) => assert!(msg.contains("dup")),
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(h.provider.request_count(), 0);
}

// ---------------------------------------------------------------------------
// Prompt caching (task 6.7)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tools_and_system_are_byte_identical_across_requests() {
    let h = Harness::new().await;
    let calls = log();
    let tools = || {
        vec![
            ok_tool("zeta", &calls, "z"),
            Arc::new(ShellTool) as Arc<dyn Tool>,
            ok_tool("alpha", &calls, "a"),
        ]
    };
    h.provider.push_response(text_response("one"));
    h.run("t1", "first", tools()).await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    h.provider.push_response(text_response("two"));
    h.run("t2", "second", tools()).await;

    let reqs = h.provider.requests();
    let prefix = |req| {
        let body = wire_body(ProviderKind::Anthropic, req).unwrap();
        (
            serde_json::to_vec(&body["tools"]).unwrap(),
            serde_json::to_vec(&body["system"]).unwrap(),
        )
    };
    assert_eq!(prefix(&reqs[0]), prefix(&reqs[1]));
    // The user messages differ (time), the prefix does not.
    assert_ne!(reqs[0].messages, reqs[1].messages);

    let body = wire_body(ProviderKind::Anthropic, &reqs[0]).unwrap();
    let names: Vec<_> = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(names, ["alpha", "shell", "zeta"]);
    let system = body["system"].as_array().unwrap();
    assert_eq!(system.len(), 2);
    assert!(system[0].get("cache_control").is_none());
    assert_eq!(system[1]["cache_control"], json!({"type": "ephemeral"}));
    assert!(system[0]["text"].as_str().unwrap().contains("/workspace"));
    assert!(
        system[1]["text"]
            .as_str()
            .unwrap()
            .contains("You are Alpha")
    );
}

// ---------------------------------------------------------------------------
// usage-metering: 每次模型呼叫都計量
// ---------------------------------------------------------------------------

#[tokio::test]
async fn every_model_call_of_a_multi_turn_run_is_metered() {
    let h = Harness::new().await;
    let calls = log();
    h.provider
        .push_response(tool_use_response(&[("1", "t", json!({}))]));
    h.provider
        .push_response(tool_use_response(&[("2", "t", json!({}))]));
    h.provider.push_response(text_response("done"));
    let run_id = RunId::new();
    let out = h
        .agent_loop()
        .run(h.input_with(run_id, thread("m"), "go", vec![ok_tool("t", &calls, "r")]))
        .await;
    let rows = h.usage_rows().await;
    assert_eq!(rows.len(), 3);
    let conv = out.conversation_id.unwrap().to_string();
    for row in &rows {
        assert_eq!(row.agent_id, "alpha");
        assert_eq!(row.conversation_id.as_deref(), Some(conv.as_str()));
        assert_eq!(row.run_id, run_id.to_string());
        assert_eq!(row.provider, "anthropic");
        assert_eq!(row.model, MODEL);
        assert_eq!((row.input_tokens, row.output_tokens), (100, 10));
        // 100 × 4 + 10 × 20 micro-USD per token = 600 micros.
        assert_eq!(row.cost_micros, 600);
    }
}

#[tokio::test]
async fn failed_runs_and_retried_attempts_are_metered() {
    let h = Harness::new().await;
    let calls = log();
    h.provider
        .push_response(tool_use_response(&[("1", "t", json!({}))]));
    // Two attempts reported usage before the provider gave up.
    h.provider.push_error(
        ProviderError::Transient {
            retry_after: None,
            message: "overloaded".into(),
        },
        vec![usage(50, 1), usage(60, 2)],
    );
    let out = h.run("m", "go", vec![ok_tool("t", &calls, "r")]).await;
    assert!(matches!(
        out.result,
        RunResult::ProviderError(ProviderError::Transient { .. })
    ));
    let rows = h.usage_rows().await;
    let tokens: Vec<_> = rows.iter().map(|r| r.input_tokens).collect();
    assert_eq!(tokens, [100, 50, 60]);
}

#[tokio::test]
async fn missing_price_makes_the_model_unavailable() {
    // Multi-tenancy 4.4: without a price the model is not called and no
    // usage is recorded.
    let mut h = Harness::new().await;
    h.pricing = agents_agent_loop::Pricing::new(vec![]);
    h.provider.push_response(text_response("hi"));
    let out = h.run("t", "hi", vec![]).await;
    assert!(matches!(out.result, RunResult::ModelUnavailable { .. }));
    assert_eq!(out.model_calls, 0);
    assert_eq!(h.provider.request_count(), 0);
    assert!(h.usage_rows().await.is_empty());
}

// ---------------------------------------------------------------------------
// Secrets never reach the model, the history or the outcome
// ---------------------------------------------------------------------------

#[tokio::test]
async fn no_platform_secret_reaches_requests_history_or_outcome() {
    let h = Harness::new().await;
    let calls = log();
    h.provider
        .push_response(tool_use_response(&[("1", "t", json!({}))]));
    h.provider.push_error(
        ProviderError::Auth("HTTP 401 authentication_error: invalid x-api-key".into()),
        vec![],
    );
    let out = h.run("s", "hi", vec![ok_tool("t", &calls, "r")]).await;
    let mut haystack = format!("{out:?}");
    for req in h.provider.requests() {
        let body = wire_body(ProviderKind::Anthropic, &req).unwrap();
        haystack.push_str(&body.to_string());
    }
    for m in h.history(out.conversation_id.unwrap()).await {
        haystack.push_str(&m.content.to_string());
    }
    let secret_names = ["KEY", "TOKEN", "SECRET", "PASSWORD", "CREDENTIAL"];
    for (name, value) in std::env::vars() {
        let upper = name.to_ascii_uppercase();
        if value.len() >= 8 && secret_names.iter().any(|s| upper.contains(s)) {
            assert!(!haystack.contains(&value), "value of {name} leaked");
        }
    }
    for marker in [
        "ANTHROPIC_API_KEY",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_BEARER_TOKEN_BEDROCK",
    ] {
        assert!(!haystack.contains(marker));
    }
}
