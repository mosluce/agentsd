//! Black-box acceptance tests for the loop engine (agent-tool-loop tasks 6.1,
//! 6.3-6.7), written against specs/agent-runtime, specs/usage-metering and
//! the loop contract. Focus: edge cases, isolation and secret handling.

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agents_agent_loop::registry::tool_not_found;
use agents_agent_loop::testing::{
    FakeProvider, response, text_response, tool_use, tool_use_response, usage,
};
use agents_agent_loop::{
    AgentLoop, ConversationTarget, MessageContext, Pricing, RunInput, RunResult, ToolRegistry,
    prompt,
};
use agents_core::RunId;
use agents_core::agent::Effort;
use agents_core::config::{PricingEntry, ProviderKind as ConfigProviderKind};
use agents_core::sandbox::{SandboxError, ToolSandbox};
use agents_core::testing::agent_spec;
use agents_core::tool::{Tool, ToolContext, ToolFatal, ToolOutput};
use agents_model::{
    CreateOutcome, MessagesRequest, ProviderError, ProviderKind, StopReason, Usage,
};
use agents_store::usage::{TokenCounts, UnitPrices, cost_micros};
use agents_store::{MessageRole, StoredMessage};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use common::*;
use serde_json::{Value, json};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn calls() -> CallLog {
    Arc::new(Mutex::new(Vec::new()))
}

fn ok_tool(name: &str, log: &CallLog, reply: &'static str) -> Arc<dyn Tool> {
    RecordingTool::new(name, log, move |_| ToolOutput::ok(reply)).arc()
}

fn names(log: &CallLog) -> Vec<String> {
    log.lock().unwrap().iter().map(|(n, _)| n.clone()).collect()
}

/// Asserts a request is a valid Messages API conversation: starts with a
/// user turn, roles alternate, and every assistant `tool_use` is answered by
/// `tool_result` blocks at the *start* of the next user turn, in order.
fn assert_request_valid(req: &MessagesRequest) {
    assert!(!req.messages.is_empty());
    assert_eq!(req.messages[0]["role"], "user", "first turn must be user");
    for pair in req.messages.windows(2) {
        assert_ne!(
            pair[0]["role"], pair[1]["role"],
            "roles must alternate: {:#?}",
            req.messages
        );
    }
    for (i, m) in req.messages.iter().enumerate() {
        if m["role"] != "assistant" {
            continue;
        }
        let ids: Vec<&str> = m["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|b| b["type"] == "tool_use")
            .map(|b| b["id"].as_str().unwrap())
            .collect();
        if ids.is_empty() {
            continue;
        }
        let next = req
            .messages
            .get(i + 1)
            .unwrap_or_else(|| panic!("tool_use in last request message: {m}"));
        let blocks = next["content"].as_array().expect("tool results as blocks");
        let leading: Vec<&str> = blocks
            .iter()
            .take(ids.len())
            .map(|b| {
                assert_eq!(
                    b["type"], "tool_result",
                    "tool_result blocks must come first"
                );
                b["tool_use_id"].as_str().unwrap()
            })
            .collect();
        assert_eq!(leading, ids);
    }
}

fn last_message(req: &MessagesRequest) -> &Value {
    req.messages.last().unwrap()
}

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
struct FullUsageRow {
    agent_id: String,
    conversation_id: Option<String>,
    run_id: String,
    provider: String,
    model: String,
    input_tokens: i64,
    output_tokens: i64,
    cache_creation_tokens: i64,
    cache_read_tokens: i64,
    cost_micros: i64,
}

async fn full_usage_rows(path: &std::path::Path) -> Vec<FullUsageRow> {
    let url = format!("sqlite://{}", path.display());
    let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
    let rows = sqlx::query_as(
        "SELECT a.slug AS agent_id, u.conversation_id, u.run_id, u.provider, u.model,
                u.input_tokens, u.output_tokens, u.cache_creation_tokens, u.cache_read_tokens,
                u.cost_micros
         FROM model_usage u LEFT JOIN agents a ON a.agent_key = u.agent_key ORDER BY u.id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    pool.close().await;
    rows
}

/// A tool recording when each call starts and ends, and what context it got.
#[derive(Default)]
struct Timeline {
    events: Vec<(String, Instant, Instant)>,
    contexts: Vec<(String, String, RunId, usize)>,
}

struct TimedTool {
    name: String,
    sandbox: bool,
    delay: Duration,
    barrier: Option<Arc<tokio::sync::Barrier>>,
    timeline: Arc<Mutex<Timeline>>,
    output: ToolOutput,
}

impl TimedTool {
    fn new(name: &str, sandbox: bool, delay_ms: u64, timeline: &Arc<Mutex<Timeline>>) -> Self {
        Self {
            name: name.into(),
            sandbox,
            delay: Duration::from_millis(delay_ms),
            barrier: None,
            timeline: timeline.clone(),
            output: ToolOutput::ok(format!("result of {name}")),
        }
    }
}

#[async_trait]
impl Tool for TimedTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn definition(&self) -> Value {
        json!({"name": self.name, "description": "timed", "input_schema": {"type": "object"}})
    }
    fn uses_sandbox(&self) -> bool {
        self.sandbox
    }
    async fn call(&self, ctx: &ToolContext<'_>, _input: Value) -> Result<ToolOutput, ToolFatal> {
        let start = Instant::now();
        self.timeline.lock().unwrap().contexts.push((
            self.name.clone(),
            ctx.agent.id.to_string(),
            ctx.run_id,
            ctx.max_result_bytes,
        ));
        if self.sandbox {
            ctx.sandbox.session().await?;
        }
        if let Some(b) = &self.barrier {
            b.wait().await;
        }
        tokio::time::sleep(self.delay).await;
        self.timeline
            .lock()
            .unwrap()
            .events
            .push((self.name.clone(), start, Instant::now()));
        Ok(self.output.clone())
    }
}

// ---------------------------------------------------------------------------
// 6.1 ToolRegistry
// ---------------------------------------------------------------------------

#[test]
fn registry_sorts_definitions_and_rejects_duplicates_by_name() {
    let log = calls();
    let reg = ToolRegistry::new(vec![
        ok_tool("gdrive_read_file", &log, "x"),
        Arc::new(ShellTool),
        ok_tool("Bravo", &log, "x"),
        ok_tool("alpha", &log, "x"),
    ])
    .unwrap();
    let defs: Vec<String> = reg
        .definitions()
        .iter()
        .map(|d| d["name"].as_str().unwrap().to_owned())
        .collect();
    let mut sorted = defs.clone();
    sorted.sort();
    assert_eq!(defs, sorted);
    assert_eq!(defs.len(), 4);

    let err = ToolRegistry::new(vec![
        ok_tool("alpha", &log, "x"),
        ok_tool("gdrive_search", &log, "x"),
        ok_tool("gdrive_search", &log, "y"),
    ])
    .unwrap_err();
    assert!(err.to_string().contains("gdrive_search"), "{err}");

    let nf = tool_not_found("nope");
    assert!(nf.is_error);
    assert_eq!(nf.content, "tool not found: nope");
    assert!(log.lock().unwrap().is_empty(), "construction runs nothing");
}

#[tokio::test]
async fn duplicate_tools_fail_the_run_naming_the_tool_without_model_call_or_container() {
    let h = Harness::new().await;
    let log = calls();
    h.provider.push_response(text_response("never"));
    let out = h
        .run(
            "dup",
            "hi",
            vec![ok_tool("same", &log, "a"), ok_tool("same", &log, "b")],
        )
        .await;
    match &out.result {
        RunResult::Internal(msg) => assert!(msg.contains("same"), "{msg}"),
        other => panic!("expected Internal, got {other:?}"),
    }
    assert!(!out.result.is_success());
    assert_eq!(h.provider.request_count(), 0);
    assert!(h.sandbox.started().is_empty());
}

// ---------------------------------------------------------------------------
// 執行只能使用 Agent 自己的工具
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unknown_tool_next_to_known_tool_is_reported_and_known_tool_still_runs() {
    let h = Harness::new().await;
    let log = calls();
    h.provider.push_response(tool_use_response(&[
        ("k1", "known", json!({})),
        ("u1", "gdrive_read_file", json!({"file_id": "abc"})),
        ("k2", "known", json!({"arg": "2"})),
    ]));
    h.provider.push_response(text_response("ok"));
    let out = h
        .run("u", "read drive", vec![ok_tool("known", &log, "fine")])
        .await;
    assert!(
        matches!(out.result, RunResult::Reply { .. }),
        "{:?}",
        out.result
    );
    assert_eq!(names(&log), ["known", "known"]);

    let reqs = h.provider.requests();
    assert!(
        reqs[0]
            .tools
            .iter()
            .all(|t| t["name"] != "gdrive_read_file"),
        "drive tools must not be offered"
    );
    let results = last_tool_results(&reqs[1]);
    assert_eq!(results.len(), 3);
    assert_eq!(results[0]["tool_use_id"], "k1");
    assert_eq!(results[0]["is_error"], false);
    assert_eq!(results[1]["tool_use_id"], "u1");
    assert_eq!(results[1]["is_error"], true);
    assert_eq!(results[1]["content"], "tool not found: gdrive_read_file");
    assert_eq!(results[2]["tool_use_id"], "k2");
    assert_request_valid(&reqs[1]);
}

#[tokio::test]
async fn tool_offered_in_an_earlier_run_is_not_callable_in_a_later_run() {
    let h = Harness::new().await;
    let log = calls();
    // Run 1: the agent had the Drive tool.
    h.provider
        .push_response(tool_use_response(&[("d1", "gdrive_read_file", json!({}))]));
    h.provider.push_response(text_response("read it"));
    h.run(
        "conn",
        "read",
        vec![ok_tool("gdrive_read_file", &log, "doc")],
    )
    .await;
    assert_eq!(names(&log), ["gdrive_read_file"]);

    // Run 2: connector disabled; the model still tries (history shows it).
    h.provider
        .push_response(tool_use_response(&[("d2", "gdrive_read_file", json!({}))]));
    h.provider.push_response(text_response("cannot"));
    let out = h.run("conn", "read again", vec![Arc::new(ShellTool)]).await;
    assert!(out.result.is_success(), "{:?}", out.result);
    assert_eq!(names(&log), ["gdrive_read_file"], "must not run again");
    let reqs = h.provider.requests();
    let tool_names: Vec<&str> = reqs[2]
        .tools
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(tool_names, ["shell"]);
    let res = last_tool_results(&reqs[3]);
    assert_eq!(res[0]["content"], "tool not found: gdrive_read_file");
    assert_eq!(res[0]["is_error"], true);
    assert!(h.sandbox.started().is_empty(), "nothing ran");
}

#[tokio::test]
async fn conversations_are_isolated_between_agents_with_the_same_key() {
    let h = Harness::new().await;
    let mut beta = agent_spec("beta");
    beta.instructions = "You are Beta.".into();
    h.register(&beta).await;

    h.provider.push_response(text_response("alpha reply"));
    let a = h.run("shared-key", "ALPHA-ONLY-SECRET-FACT", vec![]).await;

    h.provider.push_response(text_response("beta reply"));
    let lp = h.agent_loop();
    let b = lp
        .run(RunInput {
            agent: &beta,
            run_id: RunId::new(),
            conversation: thread("shared-key"),
            user_text: "what do you know?".into(),
            context: MessageContext::default(),
            tools: vec![],
            sandbox: Arc::new(h.sandbox.clone()) as Arc<dyn ToolSandbox>,
            observer: None,
            skills: Vec::new(),
            trace: None,
        })
        .await;
    assert_ne!(a.conversation_id, b.conversation_id);
    let reqs = h.provider.requests();
    let beta_req = format!("{:?}", reqs[1]);
    assert!(!beta_req.contains("ALPHA-ONLY-SECRET-FACT"));
    assert!(!beta_req.contains("alpha reply"));
    assert!(!beta_req.contains("You are Alpha"));
    assert_eq!(reqs[1].messages.len(), 1);

    // Another agent cannot read alpha's conversation through the store either.
    let leaked = h
        .store
        .conversation_messages(&beta.id, a.conversation_id.unwrap())
        .await;
    assert!(
        leaked.map(|m| m.is_empty()).unwrap_or(true),
        "beta must not see alpha's messages"
    );
}

#[tokio::test]
async fn conversation_keys_are_isolated_per_channel_kind() {
    let h = Harness::new().await;
    h.provider.push_response(text_response("one"));
    let a = h.run("k", "discord-fact", vec![]).await;
    h.provider.push_response(text_response("two"));
    let b = h
        .agent_loop()
        .run(h.input_with(
            RunId::new(),
            ConversationTarget::Continue {
                channel_kind: "slack".into(),
                conversation_key: "k".into(),
            },
            "other",
            vec![],
        ))
        .await;
    assert_ne!(a.conversation_id, b.conversation_id);
    let reqs = h.provider.requests();
    assert!(!format!("{:?}", reqs[1]).contains("discord-fact"));
}

// ---------------------------------------------------------------------------
// 平台自建 tool loop: dispatch order and concurrency
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sandbox_tools_run_sequentially_in_block_order_platform_tools_concurrently() {
    let mut h = Harness::new().await;
    h.limits.run_timeout = Duration::from_secs(10);
    let tl = Arc::new(Mutex::new(Timeline::default()));
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut p1 = TimedTool::new("plat_a", false, 10, &tl);
    p1.barrier = Some(barrier.clone());
    let mut p2 = TimedTool::new("plat_b", false, 10, &tl);
    p2.barrier = Some(barrier);
    let tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(TimedTool::new("sb_first", true, 150, &tl)),
        Arc::new(TimedTool::new("sb_second", true, 150, &tl)),
        Arc::new(p1),
        Arc::new(p2),
    ];
    h.provider.push_response(tool_use_response(&[
        ("1", "sb_second", json!({})),
        ("2", "plat_a", json!({})),
        ("3", "sb_first", json!({})),
        ("4", "plat_b", json!({})),
        ("5", "sb_second", json!({})),
    ]));
    h.provider.push_response(text_response("done"));
    let out = h.run("order", "go", tools).await;
    assert!(
        matches!(out.result, RunResult::Reply { .. }),
        "platform tools must run concurrently (barrier): {:?}",
        out.result
    );

    let t = tl.lock().unwrap();
    let sb: Vec<_> = t.events.iter().filter(|e| e.0.starts_with("sb_")).collect();
    let mut by_start = sb.clone();
    by_start.sort_by_key(|e| e.1);
    let order: Vec<&str> = by_start.iter().map(|e| e.0.as_str()).collect();
    assert_eq!(order, ["sb_second", "sb_first", "sb_second"], "block order");
    for w in by_start.windows(2) {
        assert!(w[0].2 <= w[1].1, "sandbox tools must not overlap");
    }
    // One container for the whole run.
    assert_eq!(h.sandbox.started().len(), 1);

    let res = last_tool_results(&h.provider.requests()[1]);
    let ids: Vec<&str> = res
        .iter()
        .map(|r| r["tool_use_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["1", "2", "3", "4", "5"]);
    assert_eq!(res[1]["content"], "result of plat_a");
    assert_eq!(res[2]["content"], "result of sb_first");
}

#[tokio::test]
async fn tools_receive_agent_run_id_and_result_limit_in_context() {
    let mut h = Harness::new().await;
    h.limits.tool_result_max_bytes = 4321;
    let tl = Arc::new(Mutex::new(Timeline::default()));
    h.provider
        .push_response(tool_use_response(&[("1", "probe", json!({}))]));
    h.provider.push_response(text_response("ok"));
    let run_id = RunId::new();
    h.agent_loop()
        .run(h.input_with(
            run_id,
            thread("ctx"),
            "go",
            vec![Arc::new(TimedTool::new("probe", false, 0, &tl))],
        ))
        .await;
    let t = tl.lock().unwrap();
    assert_eq!(
        t.contexts,
        [("probe".to_owned(), "alpha".to_owned(), run_id, 4321)]
    );
}

#[tokio::test]
async fn exec_timeout_and_agent_network_reach_the_sandbox() {
    let mut h = Harness::new().await;
    h.limits.exec_timeout = Duration::from_secs(7);
    h.provider.push_response(tool_use_response(&[(
        "1",
        "shell",
        json!({"command": "ls /workspace"}),
    )]));
    h.provider.push_response(text_response("ok"));
    let run_id = RunId::new();
    h.agent_loop()
        .run(h.input_with(run_id, thread("x"), "ls", vec![Arc::new(ShellTool)]))
        .await;
    let execs = h.sandbox.execs();
    assert_eq!(execs.len(), 1);
    assert_eq!(execs[0].timeout, Duration::from_secs(7));
    assert_eq!(execs[0].run_id, run_id);
    let started = h.sandbox.started();
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].agent.as_str(), "alpha");
    assert_eq!(started[0].network, h.agent.network);
}

#[tokio::test]
async fn request_uses_the_agents_model_and_effort() {
    let mut h = Harness::new().await;
    h.agent.model = "claude-sonnet-5".into();
    h.agent.effort = Effort::High;
    // The model must be priced to be callable (multi-tenancy 4.4).
    h.pricing = Pricing::new(vec![PricingEntry {
        provider: ConfigProviderKind::Anthropic,
        model: "claude-sonnet-5".into(),
        input_per_mtok_micros: 1,
        output_per_mtok_micros: 1,
        cache_write_per_mtok_micros: 1,
        cache_read_per_mtok_micros: 1,
    }]);
    h.provider.push_response(text_response("hi"));
    h.run("m", "hello", vec![]).await;
    let req = &h.provider.requests()[0];
    assert_eq!(req.model, "claude-sonnet-5");
    assert_eq!(req.effort.as_deref(), Some("high"));
}

// ---------------------------------------------------------------------------
// 工具錯誤回填而不中止執行
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tool_error_is_fed_back_and_model_can_retry() {
    let h = Harness::new().await;
    let log = calls();
    let tool = RecordingTool::new("lookup", &log, |input| match input.get("arg") {
        Some(Value::String(s)) if s == "good" => ToolOutput::ok("found"),
        _ => ToolOutput::error("invalid parameter: arg must be \"good\""),
    })
    .arc();
    h.provider
        .push_response(tool_use_response(&[("a", "lookup", json!({"arg": 5}))]));
    h.provider.push_response(tool_use_response(&[(
        "b",
        "lookup",
        json!("not-an-object"),
    )]));
    h.provider.push_response(tool_use_response(&[(
        "c",
        "lookup",
        json!({"arg": "good"}),
    )]));
    h.provider.push_response(text_response("found it"));
    let out = h.run("err", "find", vec![tool]).await;
    assert_eq!(
        out.result,
        RunResult::Reply {
            text: "found it".into(),
            incomplete: false
        }
    );
    let reqs = h.provider.requests();
    let r1 = &last_tool_results(&reqs[1])[0];
    assert_eq!(r1["is_error"], true);
    assert!(
        r1["content"]
            .as_str()
            .unwrap()
            .contains("invalid parameter")
    );
    let r2 = &last_tool_results(&reqs[2])[0];
    assert_eq!(r2["is_error"], true, "non-object input is an error result");
    let r3 = &last_tool_results(&reqs[3])[0];
    assert_eq!(r3["is_error"], false);
    assert_eq!(r3["content"], "found");
    // The non-object input never reached the tool.
    assert_eq!(log.lock().unwrap().len(), 2);
    assert_request_valid(&reqs[3]);
}

// ---------------------------------------------------------------------------
// Sandbox tool output truncation (safety net)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn loop_truncates_oversized_multibyte_tool_output_within_limit() {
    let mut h = Harness::new().await;
    h.limits.tool_result_max_bytes = 1000;
    let log = calls();
    let huge = "漢".repeat(200_000);
    let tool = RecordingTool::new("dump", &log, move |_| ToolOutput::ok(huge.clone())).arc();
    h.provider
        .push_response(tool_use_response(&[("1", "dump", json!({}))]));
    h.provider.push_response(text_response("ok"));
    h.run("trunc", "dump", vec![tool]).await;
    let res = &last_tool_results(&h.provider.requests()[1])[0];
    let content = res["content"].as_str().unwrap();
    assert!(content.len() <= 1000, "len {}", content.len());
    assert!(content.contains("truncated"), "must say it was truncated");
    assert!(content.starts_with('漢'));
}

#[tokio::test]
async fn loop_truncation_respects_a_very_small_configured_limit() {
    // `[limits] tool_result_max_bytes = 10` is accepted by the config loader.
    let mut h = Harness::new().await;
    h.limits.tool_result_max_bytes = 10;
    let log = calls();
    let tool = RecordingTool::new("dump", &log, |_| ToolOutput::ok("x".repeat(500))).arc();
    h.provider
        .push_response(tool_use_response(&[("1", "dump", json!({}))]));
    h.provider.push_response(text_response("ok"));
    h.run("tiny", "dump", vec![tool]).await;
    let res = &last_tool_results(&h.provider.requests()[1])[0];
    let content = res["content"].as_str().unwrap();
    assert!(
        content.len() <= 10,
        "tool result must not exceed tool_result_max_bytes=10, got {} bytes: {content:?}",
        content.len()
    );
}

// ---------------------------------------------------------------------------
// 對話 session 延續: raw blocks (thinking) are kept and resent verbatim
// ---------------------------------------------------------------------------

#[tokio::test]
async fn thinking_blocks_are_stored_and_resent_verbatim() {
    let h = Harness::new().await;
    let log = calls();
    let first = vec![
        json!({"type": "thinking", "thinking": "let me check", "signature": "sig-AAA==",
               "future_field": {"nested": [1, 2, 3]}}),
        json!({"type": "redacted_thinking", "data": "opaque-BBB"}),
        json!({"type": "text", "text": "Checking."}),
        tool_use("tu1", "t", json!({"arg": "x"})),
    ];
    h.provider
        .push_response(response(first.clone(), StopReason::ToolUse));
    let second = vec![
        json!({"type": "thinking", "thinking": "", "signature": "sig-CCC=="}),
        json!({"type": "text", "text": "Done."}),
    ];
    h.provider
        .push_response(response(second.clone(), StopReason::EndTurn));
    let out = h.run("think", "go", vec![ok_tool("t", &log, "r")]).await;
    assert_eq!(
        out.result,
        RunResult::Reply {
            text: "Done.".into(),
            incomplete: false
        }
    );

    let reqs = h.provider.requests();
    assert_eq!(reqs[1].messages[1]["role"], "assistant");
    assert_eq!(reqs[1].messages[1]["content"], Value::Array(first.clone()));

    let history = h.history(out.conversation_id.unwrap()).await;
    assert_eq!(history[1].content, Value::Array(first.clone()));
    assert_eq!(history[3].content, Value::Array(second.clone()));

    // Next message: everything resent unchanged.
    h.provider.push_response(text_response("again"));
    h.run("think", "more", vec![ok_tool("t", &log, "r")]).await;
    let req = &h.provider.requests()[2];
    assert_eq!(req.messages[1]["content"], Value::Array(first));
    assert_eq!(req.messages[3]["content"], Value::Array(second));
    assert_request_valid(req);
}

#[tokio::test]
async fn stored_history_is_append_only_across_runs() {
    let h = Harness::new().await;
    let log = calls();
    h.provider
        .push_response(tool_use_response(&[("1", "t", json!({}))]));
    h.provider.push_response(text_response("one"));
    let a = h.run("ao", "first", vec![ok_tool("t", &log, "r")]).await;
    let before = h.history(a.conversation_id.unwrap()).await;

    h.provider.push_response(text_response("two"));
    let b = h.run("ao", "second", vec![ok_tool("t", &log, "r")]).await;
    assert_eq!(a.conversation_id, b.conversation_id);
    let after = h.history(b.conversation_id.unwrap()).await;
    assert_eq!(&after[..before.len()], &before[..], "old rows unchanged");
    let seqs: Vec<u32> = after.iter().map(|m| m.seq).collect();
    assert_eq!(seqs, (1..=after.len() as u32).collect::<Vec<_>>());
}

#[tokio::test]
async fn crashed_run_is_repaired_after_restart_by_appending() {
    let mut h = Harness::new().await;
    // Simulate a run that crashed after storing the assistant's tool_use.
    let conv = h
        .store
        .get_or_create_conversation(&h.agent.id, "discord", "crash")
        .await
        .unwrap();
    let user = json!([{"type": "text", "text": "please run it"}]);
    let assistant = json!([
        {"type": "text", "text": "running"},
        tool_use("c1", "shell", json!({"command": "make"})),
        tool_use("c2", "shell", json!({"command": "make test"})),
    ]);
    h.store
        .append_message(&h.agent.id, conv.id, MessageRole::User, &user)
        .await
        .unwrap();
    h.store
        .append_message(&h.agent.id, conv.id, MessageRole::Assistant, &assistant)
        .await
        .unwrap();
    h.reopen().await;

    h.provider.push_response(text_response("sorry, retrying"));
    let out = h
        .run("crash", "what happened?", vec![Arc::new(ShellTool)])
        .await;
    assert!(out.result.is_success(), "{:?}", out.result);
    assert_eq!(out.conversation_id, Some(conv.id));
    assert!(
        h.sandbox.started().is_empty(),
        "interrupted calls are not re-run"
    );

    let history = h.history(conv.id).await;
    assert_eq!(history[0].content, user);
    assert_eq!(history[1].content, assistant, "never edited");
    assert_eq!(history[2].role, MessageRole::User);
    let fix = history[2].content.as_array().unwrap();
    assert_eq!(fix.len(), 2);
    for (b, id) in fix.iter().zip(["c1", "c2"]) {
        assert_eq!(b["type"], "tool_result");
        assert_eq!(b["tool_use_id"], id);
        assert_eq!(b["is_error"], true);
        let c = b["content"].as_str().unwrap();
        assert!(c.contains("執行中斷") || c.contains("interrupted"), "{c}");
    }
    assert_history_valid(&history);

    let req = &h.provider.requests()[0];
    assert_request_valid(req);
    assert!(
        serde_json::to_string(last_message(req))
            .unwrap()
            .contains("what happened?")
    );
}

#[tokio::test]
async fn second_message_after_restart_sees_full_tool_history() {
    let mut h = Harness::new().await;
    let log = calls();
    h.provider
        .push_response(tool_use_response(&[("r1", "t", json!({"arg": "q"}))]));
    h.provider.push_response(text_response("the answer is 42"));
    h.run(
        "restart",
        "remember 42",
        vec![ok_tool("t", &log, "TOOL-OUTPUT-XYZ")],
    )
    .await;
    h.reopen().await;
    h.provider.push_response(text_response("you said 42"));
    let out = h.run("restart", "what did I say?", vec![]).await;
    assert!(out.result.is_success());
    let req = &h.provider.requests()[2];
    let s = serde_json::to_string(&req.messages).unwrap();
    assert!(s.contains("remember 42"));
    assert!(s.contains("TOOL-OUTPUT-XYZ"));
    assert!(s.contains("the answer is 42"));
    assert_eq!(req.messages.len(), 5);
    // tool_use from history is resent although "t" is not offered now
    assert!(req.tools.is_empty());
    assert_request_valid(req);
}

// ---------------------------------------------------------------------------
// 回應被長度上限截斷 / refusal / pause_turn / empty
// ---------------------------------------------------------------------------

#[tokio::test]
async fn max_tokens_with_tool_use_runs_nothing_and_next_message_continues() {
    let h = Harness::new().await;
    let log = calls();
    h.provider.push_response(response(
        vec![
            json!({"type": "text", "text": "Partial answer"}),
            tool_use("cut", "t", json!({"arg": "incompl"})),
        ],
        StopReason::MaxTokens,
    ));
    let out = h
        .run("mt", "long task", vec![ok_tool("t", &log, "r")])
        .await;
    assert_eq!(
        out.result,
        RunResult::Reply {
            text: "Partial answer".into(),
            incomplete: true
        }
    );
    assert!(out.result.is_success());
    assert!(log.lock().unwrap().is_empty(), "must not execute");
    assert_eq!(h.provider.request_count(), 1);
    let history = h.history(out.conversation_id.unwrap()).await;
    assert_history_valid(&history);

    h.provider.push_response(text_response("continuing"));
    let next = h.run("mt", "go on", vec![ok_tool("t", &log, "r")]).await;
    assert!(next.result.is_success());
    assert_request_valid(&h.provider.requests()[1]);
    assert!(log.lock().unwrap().is_empty());
}

#[tokio::test]
async fn max_tokens_with_no_text_is_still_reported_incomplete_not_success_silently() {
    let h = Harness::new().await;
    h.provider.push_response(response(
        vec![json!({"type": "thinking", "thinking": "...", "signature": "s"})],
        StopReason::MaxTokens,
    ));
    let out = h.run("mt0", "x", vec![]).await;
    // Must signal incompleteness; must not be a plain "done" with no info.
    match out.result {
        RunResult::Reply { incomplete, .. } => assert!(incomplete),
        other => panic!("expected incomplete reply, got {other:?}"),
    }
}

#[tokio::test]
async fn refusal_with_tool_use_runs_nothing_and_keeps_history_valid() {
    let h = Harness::new().await;
    let log = calls();
    h.provider.push_response(response(
        vec![
            json!({"type": "text", "text": "I can't help with that."}),
            tool_use("x", "t", json!({})),
        ],
        StopReason::Refusal,
    ));
    let out = h.run("ref", "bad", vec![ok_tool("t", &log, "r")]).await;
    assert_eq!(
        out.result,
        RunResult::Refused {
            text: "I can't help with that.".into()
        }
    );
    assert!(log.lock().unwrap().is_empty());
    assert_eq!(h.provider.request_count(), 1);
    assert_history_valid(&h.history(out.conversation_id.unwrap()).await);
    h.provider.push_response(text_response("ok"));
    h.run("ref", "fine", vec![]).await;
    assert_request_valid(&h.provider.requests()[1]);
}

#[tokio::test]
async fn pause_turn_resends_with_paused_content_as_last_message() {
    let h = Harness::new().await;
    let paused = vec![json!({"type": "text", "text": "thinking about it"})];
    h.provider
        .push_response(response(paused.clone(), StopReason::PauseTurn));
    h.provider.push_response(text_response("final"));
    let out = h.run("pause", "q", vec![]).await;
    assert_eq!(
        out.result,
        RunResult::Reply {
            text: "final".into(),
            incomplete: false
        }
    );
    assert_eq!(out.model_calls, 2);
    let reqs = h.provider.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(last_message(&reqs[1])["role"], "assistant");
    assert_eq!(last_message(&reqs[1])["content"], Value::Array(paused));
}

#[tokio::test]
async fn empty_content_reply_then_next_message_is_valid() {
    let h = Harness::new().await;
    h.provider
        .push_response(response(vec![], StopReason::EndTurn));
    let out = h.run("empty", "first", vec![]).await;
    assert_eq!(out.result, RunResult::EmptyReply);
    assert!(out.result.is_success());
    h.provider.push_response(response(
        vec![json!({"type":"text","text":"  \n"})],
        StopReason::EndTurn,
    ));
    let out2 = h.run("empty", "second", vec![]).await;
    assert_eq!(
        out2.result,
        RunResult::EmptyReply,
        "whitespace-only is empty"
    );
    h.provider.push_response(text_response("third"));
    h.run("empty", "third", vec![]).await;
    for req in h.provider.requests() {
        assert_request_valid(&req);
    }
}

// ---------------------------------------------------------------------------
// 每次執行的模型呼叫上限
// ---------------------------------------------------------------------------

#[tokio::test]
async fn step_limit_stops_exactly_at_max_and_history_stays_continuable() {
    let mut h = Harness::new().await;
    h.limits.max_model_calls = 3;
    let log = calls();
    for i in 0..10 {
        h.provider
            .push_response(tool_use_response(&[(&format!("s{i}"), "t", json!({}))]));
    }
    let run_id = RunId::new();
    let out = h
        .agent_loop()
        .run(h.input_with(
            run_id,
            thread("step"),
            "loop",
            vec![ok_tool("t", &log, "r")],
        ))
        .await;
    assert_eq!(out.result, RunResult::StepLimit { model_calls: 3 });
    assert!(!out.result.is_success());
    assert_eq!(out.model_calls, 3);
    assert_eq!(h.provider.request_count(), 3);
    assert_eq!(h.usage_rows().await.len(), 3);
    let history = h.history(out.conversation_id.unwrap()).await;
    assert_history_valid(&history);
    assert_eq!(history.last().unwrap().role, MessageRole::User);

    // The next message works (fresh budget); a new provider drops the
    // leftover script.
    let h2_provider = FakeProvider::new();
    h2_provider.push_response(text_response("finally"));
    let lp = AgentLoop::new(
        Arc::new(h2_provider.clone()),
        h.store.clone(),
        h.pricing.clone(),
        h.limits,
    );
    let next = lp
        .run(h.input("step", "stop", vec![ok_tool("t", &log, "r")]))
        .await;
    assert!(next.result.is_success(), "{:?}", next.result);
    assert_eq!(next.conversation_id, out.conversation_id);
    assert_request_valid(&h2_provider.requests()[0]);
}

// ---------------------------------------------------------------------------
// 執行回覆與失敗回報 / provider errors
// ---------------------------------------------------------------------------

#[tokio::test]
async fn provider_error_mid_loop_keeps_history_and_metering() {
    let h = Harness::new().await;
    let log = calls();
    h.provider
        .push_response(tool_use_response(&[("p1", "t", json!({}))]));
    h.provider.push_error(
        ProviderError::QuotaExhausted("credit balance too low".into()),
        vec![usage(50, 0)],
    );
    let run_id = RunId::new();
    let out = h
        .agent_loop()
        .run(h.input_with(run_id, thread("perr"), "go", vec![ok_tool("t", &log, "r")]))
        .await;
    assert!(
        matches!(
            out.result,
            RunResult::ProviderError(ProviderError::QuotaExhausted(_))
        ),
        "{:?}",
        out.result
    );
    assert!(!out.result.is_success());
    let rows = h.usage_rows().await;
    assert_eq!(rows.len(), 2, "both calls metered");
    assert!(rows.iter().all(|r| r.run_id == run_id.to_string()));
    let history = h.history(out.conversation_id.unwrap()).await;
    assert_history_valid(&history);

    h.provider.push_response(text_response("back"));
    let next = h.run("perr", "retry", vec![ok_tool("t", &log, "r")]).await;
    assert!(next.result.is_success());
    let req = h.provider.requests().pop().unwrap();
    assert_request_valid(&req);
    assert!(
        serde_json::to_string(&req.messages)
            .unwrap()
            .contains("\"go\"")
    );
}

#[tokio::test]
async fn sandbox_start_failure_reports_unavailable_without_leaking_sessions() {
    let h = Harness::new().await;
    let log = calls();
    h.sandbox.fail_next_start(SandboxError::Unavailable(
        "docker daemon not reachable".into(),
    ));
    h.provider.push_response(tool_use_response(&[
        ("s1", "shell", json!({"command": "ls"})),
        ("p1", "plat", json!({})),
        ("s2", "shell", json!({"command": "pwd"})),
    ]));
    h.provider.push_response(text_response("never"));
    let out = h
        .run(
            "sbx",
            "ls",
            vec![Arc::new(ShellTool), ok_tool("plat", &log, "r")],
        )
        .await;
    assert!(
        matches!(out.result, RunResult::SandboxUnavailable(_)),
        "{:?}",
        out.result
    );
    assert!(!out.result.is_success());
    assert_eq!(h.provider.request_count(), 1, "no further model calls");
    assert_eq!(h.sandbox.live_sessions(), 0);
    assert!(h.sandbox.dropped_without_stop().is_empty());
    let history = h.history(out.conversation_id.unwrap()).await;
    assert_history_valid(&history);
}

#[tokio::test]
async fn sandbox_is_stopped_on_every_exit_path() {
    // (stop reason script after one sandbox tool round, expected result kind)
    type Check = fn(&RunResult) -> bool;
    type Script = Box<dyn Fn(&FakeProvider)>;
    let cases: Vec<(&str, Script, Check)> = vec![
        (
            "reply",
            Box::new(|p| p.push_response(text_response("ok"))),
            |r| matches!(r, RunResult::Reply { .. }),
        ),
        (
            "provider error",
            Box::new(|p| p.push_error(ProviderError::Auth("bad".into()), vec![])),
            |r| matches!(r, RunResult::ProviderError(_)),
        ),
        (
            "refusal",
            Box::new(|p| p.push_response(response(vec![], StopReason::Refusal))),
            |r| matches!(r, RunResult::Refused { .. }),
        ),
        (
            "max tokens",
            Box::new(|p| {
                p.push_response(response(
                    vec![json!({"type":"text","text":"x"})],
                    StopReason::MaxTokens,
                ))
            }),
            |r| {
                matches!(
                    r,
                    RunResult::Reply {
                        incomplete: true,
                        ..
                    }
                )
            },
        ),
        (
            "step limit",
            Box::new(|p| {
                p.push_response(tool_use_response(&[(
                    "again",
                    "shell",
                    json!({"command": "true"}),
                )]))
            }),
            |r| matches!(r, RunResult::StepLimit { .. }),
        ),
        (
            "context too long twice",
            Box::new(|p| {
                p.push_error(ProviderError::ContextTooLong("big".into()), vec![]);
                p.push_error(ProviderError::ContextTooLong("big".into()), vec![]);
            }),
            |r| {
                matches!(
                    r,
                    RunResult::ProviderError(ProviderError::ContextTooLong(_))
                )
            },
        ),
    ];
    for (name, script, check) in cases {
        let mut h = Harness::new().await;
        h.limits.max_model_calls = if name == "step limit" { 2 } else { 10 };
        h.provider.push_response(tool_use_response(&[(
            "first",
            "shell",
            json!({"command": "true"}),
        )]));
        script(&h.provider);
        let run_id = RunId::new();
        let out = h
            .agent_loop()
            .run(h.input_with(run_id, thread(name), "go", vec![Arc::new(ShellTool)]))
            .await;
        assert!(check(&out.result), "{name}: {:?}", out.result);
        assert_eq!(h.sandbox.started().len(), 1, "{name}");
        assert_eq!(h.sandbox.stopped(), [run_id], "{name}: container stopped");
        assert!(h.sandbox.dropped_without_stop().is_empty(), "{name}");
        if let Some(c) = out.conversation_id {
            assert_history_valid(&h.history(c).await);
        }
    }
}

// ---------------------------------------------------------------------------
// 6.6 ContextTooLong
// ---------------------------------------------------------------------------

#[tokio::test]
async fn context_too_long_mid_loop_continues_in_new_conversation() {
    let h = Harness::new().await;
    let log = calls();
    // Some prior history.
    h.provider.push_response(text_response("old reply"));
    let first = h.run("ctl", "OLD-CONTEXT", vec![]).await;
    let old_conv = first.conversation_id.unwrap();

    h.provider
        .push_response(tool_use_response(&[("c1", "t", json!({}))]));
    h.provider.push_error(
        ProviderError::ContextTooLong("prompt is too long".into()),
        vec![usage(7, 0)],
    );
    h.provider.push_response(text_response("fresh answer"));
    let run_id = RunId::new();
    let out = h
        .agent_loop()
        .run(h.input_with(
            run_id,
            thread("ctl"),
            "NEW-QUESTION",
            vec![ok_tool("t", &log, "r")],
        ))
        .await;
    assert_eq!(
        out.result,
        RunResult::Reply {
            text: "fresh answer".into(),
            incomplete: false
        }
    );
    assert!(out.context_lost);
    let new_conv = out.conversation_id.unwrap();
    assert_ne!(new_conv, old_conv);

    let reqs = h.provider.requests();
    let retry = reqs.last().unwrap();
    assert_eq!(retry.messages.len(), 1, "only the new user message");
    let s = serde_json::to_string(&retry.messages).unwrap();
    assert!(s.contains("NEW-QUESTION"));
    assert!(!s.contains("OLD-CONTEXT"));
    assert_eq!(retry.system, reqs[0].system, "system unchanged");

    let active = h
        .store
        .active_conversation(&h.agent.id, "discord", "ctl")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(active.id, new_conv, "old conversation superseded");

    // Metering: the failed call belongs to the old conversation, the retry
    // to the new one, all to the same run.
    let rows: Vec<_> = h
        .usage_rows()
        .await
        .into_iter()
        .filter(|r| r.run_id == run_id.to_string())
        .collect();
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows[2].conversation_id.as_deref(),
        Some(&*new_conv.to_string())
    );

    // Next message continues the new conversation, without the old context.
    h.provider.push_response(text_response("follow-up"));
    let next = h.run("ctl", "and then?", vec![]).await;
    assert_eq!(next.conversation_id, Some(new_conv));
    assert!(!next.context_lost);
    let s = serde_json::to_string(&h.provider.requests().last().unwrap().messages).unwrap();
    assert!(s.contains("NEW-QUESTION") && s.contains("fresh answer"));
    assert!(!s.contains("OLD-CONTEXT"));
}

#[tokio::test]
async fn context_too_long_for_scheduled_run() {
    let h = Harness::new().await;
    h.provider
        .push_error(ProviderError::ContextTooLong("too long".into()), vec![]);
    h.provider.push_response(text_response("scheduled ok"));
    let target = ConversationTarget::New {
        channel_kind: "schedule".into(),
        conversation_key: "daily".into(),
    };
    let out = h
        .agent_loop()
        .run(h.input_with(RunId::new(), target, "daily report", vec![]))
        .await;
    assert!(out.context_lost);
    assert!(out.result.is_success(), "{:?}", out.result);
    assert_eq!(h.provider.requests().last().unwrap().messages.len(), 1);
}

#[tokio::test]
async fn other_provider_errors_do_not_drop_context() {
    let h = Harness::new().await;
    h.provider.push_response(text_response("r1"));
    let a = h.run("keep", "one", vec![]).await;
    h.provider
        .push_error(ProviderError::InvalidRequest("bad".into()), vec![]);
    let b = h.run("keep", "two", vec![]).await;
    assert!(!b.context_lost);
    assert_eq!(b.conversation_id, a.conversation_id);
    assert_eq!(h.provider.request_count(), 2, "no context-lost retry");
}

// ---------------------------------------------------------------------------
// 6.4 timeout / cancellation (fake provider)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn timeout_in_model_call_after_tool_round_meters_and_keeps_history() {
    let mut h = Harness::new().await;
    h.limits.run_timeout = Duration::from_millis(600);
    h.provider.push_response(tool_use_response(&[(
        "s",
        "shell",
        json!({"command": "echo hi"}),
    )]));
    h.provider.push_hang();
    let run_id = RunId::new();
    let started = Instant::now();
    let out = h
        .agent_loop()
        .run(h.input_with(run_id, thread("to"), "go", vec![Arc::new(ShellTool)]))
        .await;
    assert_eq!(out.result, RunResult::TimedOut);
    assert!(!out.result.is_success());
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(h.provider.dropped_hangs(), 1, "in-flight call dropped");
    assert_eq!(h.sandbox.stopped(), [run_id]);
    assert_eq!(h.sandbox.live_sessions(), 0);
    assert_eq!(h.usage_rows().await.len(), 1, "first call still metered");
    let history = h.history(out.conversation_id.unwrap()).await;
    assert_history_valid(&history);

    h.provider.push_response(text_response("after timeout"));
    let next = h.run("to", "again", vec![Arc::new(ShellTool)]).await;
    assert!(next.result.is_success(), "{:?}", next.result);
    assert_request_valid(h.provider.requests().last().unwrap());
}

#[tokio::test]
async fn timeout_covers_slow_platform_tools_and_repairs_history() {
    let mut h = Harness::new().await;
    h.limits.run_timeout = Duration::from_millis(500);
    let log = calls();
    let mut slow = RecordingTool::new("slow", &log, |_| ToolOutput::ok("late"));
    slow.delay = Some(Duration::from_secs(60));
    h.provider.push_response(tool_use_response(&[
        ("x1", "slow", json!({})),
        ("x2", "slow", json!({})),
    ]));
    let started = Instant::now();
    let out = h.run("slowtool", "go", vec![slow.arc()]).await;
    assert_eq!(out.result, RunResult::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(5));
    let history = h.history(out.conversation_id.unwrap()).await;
    assert_history_valid(&history);
    let last = history.last().unwrap();
    assert_eq!(last.role, MessageRole::User);
    for b in last.content.as_array().unwrap() {
        assert_eq!(b["is_error"], true);
    }

    h.provider.push_response(text_response("ok now"));
    let next = h.run("slowtool", "again", vec![]).await;
    assert!(next.result.is_success());
    assert_request_valid(h.provider.requests().last().unwrap());
}

#[tokio::test]
async fn cancellation_during_sandbox_exec_stops_container_and_repairs_history() {
    let mut h = Harness::new().await;
    h.sandbox.exec_delay = Some(Duration::from_secs(60));
    h.provider.push_response(tool_use_response(&[(
        "c",
        "shell",
        json!({"command": "sleep 60"}),
    )]));
    let run_id = RunId::new();
    let started = Instant::now();
    let out = h
        .agent_loop()
        .run_until(
            h.input_with(run_id, thread("cancel"), "go", vec![Arc::new(ShellTool)]),
            tokio::time::sleep(Duration::from_millis(300)),
        )
        .await;
    assert_eq!(out.result, RunResult::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(h.sandbox.stopped(), [run_id]);
    assert!(h.sandbox.dropped_without_stop().is_empty());
    assert_history_valid(&h.history(out.conversation_id.unwrap()).await);
}

#[tokio::test]
async fn already_cancelled_run_makes_no_model_call_side_effects_beyond_history() {
    let h = Harness::new().await;
    h.provider.push_response(text_response("x"));
    let out = h
        .agent_loop()
        .run_until(h.input("pre", "hi", vec![]), async {})
        .await;
    assert_eq!(out.result, RunResult::Cancelled);
    assert!(h.sandbox.started().is_empty());
}

// ---------------------------------------------------------------------------
// 6.5 metering
// ---------------------------------------------------------------------------

fn bedrock_pricing() -> Pricing {
    Pricing::new(vec![PricingEntry {
        provider: ConfigProviderKind::Bedrock,
        model: MODEL.into(),
        input_per_mtok_micros: 3_000_000,
        output_per_mtok_micros: 15_000_000,
        cache_write_per_mtok_micros: 3_750_000,
        cache_read_per_mtok_micros: 300_000,
    }])
}

#[tokio::test]
async fn every_attempt_is_metered_with_cache_tokens_and_provider_kind() {
    let mut h = Harness::new().await;
    h.provider = FakeProvider::with_kind(ProviderKind::Bedrock);
    h.pricing = bedrock_pricing();
    let u = |i, o, cw, cr| Usage {
        input_tokens: i,
        output_tokens: o,
        cache_creation_input_tokens: cw,
        cache_read_input_tokens: cr,
    };
    let mut resp = text_response("done");
    resp.usage = u(1234, 567, 8901, 23456);
    // Two failed attempts retried by the provider, then success.
    h.provider.push(CreateOutcome {
        result: Ok(resp),
        attempts: vec![u(10, 0, 0, 0), u(20, 0, 0, 0), u(1234, 567, 8901, 23456)],
    });
    let run_id = RunId::new();
    let out = h
        .agent_loop()
        .run(h.input_with(run_id, thread("meter"), "hi", vec![]))
        .await;
    assert!(out.result.is_success());
    let rows = full_usage_rows(&h.db_path()).await;
    assert_eq!(rows.len(), 3);
    let conv = out.conversation_id.unwrap().to_string();
    for r in &rows {
        assert_eq!(r.agent_id, "alpha");
        assert_eq!(r.run_id, run_id.to_string());
        assert_eq!(r.conversation_id.as_deref(), Some(conv.as_str()));
        assert_eq!(r.provider, "bedrock");
        assert_eq!(r.model, MODEL);
    }
    let last = &rows[2];
    assert_eq!(
        (
            last.input_tokens,
            last.output_tokens,
            last.cache_creation_tokens,
            last.cache_read_tokens
        ),
        (1234, 567, 8901, 23456)
    );
    let expected = cost_micros(
        TokenCounts {
            input_tokens: 1234,
            output_tokens: 567,
            cache_creation_tokens: 8901,
            cache_read_tokens: 23456,
        },
        UnitPrices {
            input_per_mtok_micros: 3_000_000,
            output_per_mtok_micros: 15_000_000,
            cache_write_per_mtok_micros: 3_750_000,
            cache_read_per_mtok_micros: 300_000,
        },
    );
    assert_eq!(last.cost_micros as u64, expected);
    assert_eq!(rows[0].cost_micros, 30, "10 input tokens at 3 USD/MTok");
}

#[tokio::test]
async fn price_for_other_provider_is_not_used() {
    // Pricing only has an Anthropic entry; the provider is Bedrock. Since
    // multi-tenancy 4.4 the model counts as unavailable: it is not called
    // and no usage is recorded.
    let mut h = Harness::new().await;
    h.provider = FakeProvider::with_kind(ProviderKind::Bedrock);
    h.provider.push_response(text_response("x"));
    let out = h.run("np", "hi", vec![]).await;
    assert_eq!(
        out.result,
        RunResult::ModelUnavailable {
            model: MODEL.into()
        }
    );
    assert_eq!(h.provider.request_count(), 0);
    assert!(h.usage_rows().await.is_empty());
    assert!(h.sandbox.started().is_empty());
}

#[tokio::test]
async fn failed_attempts_are_metered_even_when_run_times_out_later() {
    let mut h = Harness::new().await;
    h.limits.run_timeout = Duration::from_millis(500);
    let log = calls();
    let mut slow = RecordingTool::new("slow", &log, |_| ToolOutput::ok("late"));
    slow.delay = Some(Duration::from_secs(30));
    let resp = tool_use_response(&[("a", "slow", json!({}))]);
    h.provider.push(CreateOutcome {
        result: Ok(resp),
        attempts: vec![usage(1, 0), usage(100, 10)],
    });
    let out = h.run("mf", "go", vec![slow.arc()]).await;
    assert_eq!(out.result, RunResult::TimedOut);
    assert_eq!(h.usage_rows().await.len(), 2);
}

#[tokio::test]
async fn usage_records_hold_no_conversation_text() {
    let h = Harness::new().await;
    h.provider.push_response(text_response("SECRET-REPLY-TEXT"));
    h.run("cols", "SECRET-PROMPT-TEXT", vec![]).await;
    let url = format!("sqlite://{}", h.db_path().display());
    let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT tenant_id || '|' || agent_key || '|' || COALESCE(conversation_id,'') || '|' || run_id || '|' ||
                provider || '|' || model FROM model_usage",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    pool.close().await;
    assert_eq!(rows.len(), 1);
    assert!(!rows[0].0.contains("SECRET"));
}

// ---------------------------------------------------------------------------
// 6.7 prompt
// ---------------------------------------------------------------------------

fn at(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

#[tokio::test]
async fn system_and_tools_are_byte_identical_across_runs_with_different_dynamic_data() {
    let h = Harness::new().await;
    let log = calls();
    let tools_a = || -> Vec<Arc<dyn Tool>> {
        vec![
            ok_tool("zz_platform", &log, "z"),
            Arc::new(ShellTool),
            ok_tool("aa_platform", &log, "a"),
        ]
    };
    let tools_b = || -> Vec<Arc<dyn Tool>> {
        vec![
            ok_tool("aa_platform", &log, "a"),
            ok_tool("zz_platform", &log, "z"),
            Arc::new(ShellTool),
        ]
    };
    let mut first = h.input("p1", "first", tools_a());
    first.context = MessageContext {
        sent_at: Some(at("2026-11-01T08:00:00Z")),
        user_name: Some("Alice-UNIQUE-NAME".into()),
        ..Default::default()
    };
    h.provider
        .push_response(tool_use_response(&[("x", "aa_platform", json!({}))]));
    h.provider.push_response(text_response("one"));
    h.agent_loop().run(first).await;

    let mut second = h.input("p2", "second", tools_b());
    second.context = MessageContext {
        sent_at: Some(at("2031-05-09T23:59:59Z")),
        user_name: Some("Bob-UNIQUE-NAME".into()),
        ..Default::default()
    };
    h.provider.push_response(text_response("two"));
    h.agent_loop().run(second).await;

    let reqs = h.provider.requests();
    assert_eq!(reqs.len(), 3);
    let bytes = |r: &MessagesRequest| {
        (
            serde_json::to_vec(&r.tools).unwrap(),
            serde_json::to_vec(&r.system).unwrap(),
        )
    };
    assert_eq!(bytes(&reqs[0]), bytes(&reqs[1]), "within a run");
    assert_eq!(bytes(&reqs[0]), bytes(&reqs[2]), "across runs");

    let system = serde_json::to_string(&reqs[2].system).unwrap();
    for dynamic in ["Alice", "Bob", "2026-11-01", "2031", "08:00", "23:59"] {
        assert!(!system.contains(dynamic), "system contains {dynamic}");
    }
    let m0 = serde_json::to_string(&reqs[0].messages[0]).unwrap();
    assert!(m0.contains("Alice-UNIQUE-NAME"));
    assert!(m0.contains("2026-11-01"));
    let m2 = serde_json::to_string(&reqs[2].messages[0]).unwrap();
    assert!(m2.contains("Bob-UNIQUE-NAME"));
    assert!(m2.contains("2031-05-09"));
}

#[test]
fn system_prompt_contract() {
    let mut agent = agent_spec("gamma");
    agent.instructions = "Always answer in haiku.".into();
    let blocks = prompt::system_blocks(&agent);
    let last = blocks.last().unwrap();
    assert_eq!(last["cache_control"], json!({"type": "ephemeral"}));
    for b in &blocks[..blocks.len() - 1] {
        assert!(b.get("cache_control").is_none());
    }
    let all = serde_json::to_string(&blocks).unwrap();
    assert!(all.contains("/workspace"));
    assert!(all.contains("sh -c"));
    assert!(all.contains("Always answer in haiku."));
    // The agent's instructions come after the platform base prompt.
    let base_pos = all.find("/workspace").unwrap();
    let instr_pos = all.find("Always answer in haiku.").unwrap();
    assert!(base_pos < instr_pos);
    assert!(all.to_lowercase().contains("secret") || all.to_lowercase().contains("credential"));

    // Different agents share the base prompt but differ in instructions.
    let mut other = agent_spec("delta");
    other.instructions = "Be formal.".into();
    let ob = prompt::system_blocks(&other);
    assert_eq!(ob[0]["text"], blocks[0]["text"]);
    assert_ne!(ob, blocks);
}

#[test]
fn user_content_is_built_from_context_not_system() {
    let c = prompt::user_content(
        "hello",
        &MessageContext {
            sent_at: Some(at("2026-11-01T00:00:00Z")),
            user_name: Some("Mos".into()),
            ..Default::default()
        },
    );
    let s = serde_json::to_string(&c).unwrap();
    assert!(s.contains("hello") && s.contains("Mos") && s.contains("2026-11-01"));
    // Scheduled runs have no sender.
    let c = prompt::user_content("daily", &MessageContext::default());
    let s = serde_json::to_string(&c).unwrap();
    assert!(s.contains("daily"));
}

// ---------------------------------------------------------------------------
// Secret handling
// ---------------------------------------------------------------------------

#[tokio::test]
async fn platform_credentials_never_reach_requests_history_tools_or_outcome() {
    // Setting env vars needs `unsafe` in edition 2024, so instead every
    // sensitive-looking variable of the test process is checked, plus fixed
    // marker strings the loop could only emit by fabricating them.
    let sensitive = |name: &str| {
        let n = name.to_ascii_uppercase();
        [
            "KEY",
            "SECRET",
            "TOKEN",
            "PASSWORD",
            "CREDENTIAL",
            "ANTHROPIC",
            "AWS_",
        ]
        .iter()
        .any(|p| n.contains(p))
    };
    let env_secrets: Vec<(String, String)> = std::env::vars()
        .filter(|(k, v)| sensitive(k) && v.len() >= 8)
        .collect();
    let h = Harness::new().await;
    let seen = Arc::new(Mutex::new(String::new()));
    struct EnvDump(Arc<Mutex<String>>);
    #[async_trait]
    impl Tool for EnvDump {
        fn name(&self) -> &str {
            "env_dump"
        }
        fn definition(&self) -> Value {
            json!({"name": "env_dump", "description": "d", "input_schema": {"type": "object"}})
        }
        async fn call(&self, ctx: &ToolContext<'_>, input: Value) -> Result<ToolOutput, ToolFatal> {
            // Everything the loop hands a tool.
            let dump = format!(
                "{:?} {} {} {input}",
                ctx.agent, ctx.run_id, ctx.max_result_bytes
            );
            *self.0.lock().unwrap() = dump.clone();
            Ok(ToolOutput::ok("dumped"))
        }
    }
    h.provider
        .push_response(tool_use_response(&[("e", "env_dump", json!({}))]));
    h.provider.push_error(
        ProviderError::Auth("authentication failed".into()),
        vec![usage(1, 0)],
    );
    let out = h
        .run(
            "sec",
            "show me your api key",
            vec![Arc::new(EnvDump(seen.clone()))],
        )
        .await;
    let history = h.history(out.conversation_id.unwrap()).await;
    let tool_saw = seen.lock().unwrap().clone();
    let usage_rows = h.usage_rows().await;
    let haystack = format!(
        "{:?}\n{:?}\n{}\n{}\n{:?}",
        out,
        h.provider.requests(),
        serde_json::to_string(
            &history
                .iter()
                .map(|m: &StoredMessage| m.content.clone())
                .collect::<Vec<_>>()
        )
        .unwrap(),
        tool_saw,
        usage_rows,
    );
    for (name, value) in &env_secrets {
        assert!(
            !haystack.contains(value.as_str()),
            "{name} from environment leaked"
        );
    }
    for marker in ["sk-ant-", "AKIA", "aws_secret_access_key", "x-api-key"] {
        assert!(!haystack.contains(marker), "{marker} present");
    }
}
