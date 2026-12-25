//! Blind acceptance tests of the run-trace capability at the platform
//! level (run-cost-trace spec `run-trace`): run records, trace files
//! written by real runs, no conversation content in traces, trace write
//! failures, interrupted runs, deletion of an agent's / tenant's traces,
//! and `agentsd run show` on a real run.

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_agent_loop::testing::{FakeProvider, text_response, tool_use_response, usage};
use agents_agent_loop::{ConversationTarget, MessageContext};
use agents_core::channel::SharedChannels;
use agents_core::config::{CompactionConfig, Config};
use agents_core::testing::{FakeChannel, TEST_TENANT_ID};
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_scheduler::ManualClock;
use agents_store::{RunRecord, RunResultKind, Store, TriggerKind};
use agents_tenancy::TenantEvent;
use agentsd::app::{AssemblyDeps, assemble};
use chrono::{TimeZone, Utc};
use common::*;
use serde_json::{Value, json};
use tokio::sync::watch;

// ------------------------------------------------------------------ setup

/// A platform assembled like `common::Platform::with`, but with optional
/// background compaction and a sandbox the test can script.
async fn platform(
    agents: &str,
    compaction: Option<CompactionConfig>,
    sandbox: FakeToolSandbox,
) -> Platform {
    let dir = tempfile::tempdir().unwrap();
    let text = config_text(dir.path(), "", agents);
    let path = dir.path().join("agents.toml");
    std::fs::write(&path, &text).unwrap();
    let mut config = Config::load(&path).unwrap();
    config.tenants.default_max_concurrent_runs = config.limits.max_concurrent_runs as u32;
    let store = Store::open(config.database_path()).await.unwrap();
    agents_toml::create(&store, agents, &config.data_dir, config.limits.resources).await;
    let provider = FakeProvider::new();
    let channel = Arc::new(FakeChannel::default());
    let clock = Arc::new(ManualClock::new(
        Utc.with_ymd_and_hms(2026, 11, 1, 8, 0, 0).unwrap(),
    ));
    let (cancel, cancel_rx) = watch::channel(false);
    let assembly = assemble(AssemblyDeps {
        store: store.clone(),
        resolver: agentsd::app::platform_resolver(Arc::new(provider.clone())),
        sandbox: Arc::new(sandbox),
        gdrive_tools: None,
        gcal_tools: None,
        github_tools: None,
        image_generation: None,
        drive: None,
        calendar: None,
        bots: None,
        channels: Some(Arc::new(SharedChannels::new(vec![channel.clone()]))),
        limits: config.limits.clone(),
        tenants: config.tenants.clone(),
        data_dir: config.data_dir.clone(),
        pricing: config.platform_pricing(),
        platform_model: None,
        cancel_runs: cancel_rx,
        clock: clock.clone(),
        http: reqwest::Client::new(),
        line: None,
        context_editing: None,
        compaction,
    })
    .await
    .unwrap();
    assembly.runner.enable_run_traces(config.data_dir.clone());
    Platform {
        dir,
        config,
        store,
        provider,
        channel,
        clock,
        cancel,
        assembly,
    }
}

fn default_agents() -> String {
    format!("{}{}", agent_toml("agent-a", ""), agent_toml("agent-b", ""))
}

async fn traced_platform() -> Platform {
    platform(&default_agents(), None, FakeToolSandbox::new()).await
}

fn compaction() -> CompactionConfig {
    CompactionConfig {
        enabled: true,
        trigger_prompt_tokens: 60_000,
        keep_recent_runs: 1,
        max_tokens: 8_192,
        model: None,
        price: None,
        // Not about the benefit gate (compaction-summary-size D2).
        min_summarized_tokens: 0,
        ..Default::default()
    }
}

async fn all_runs(p: &Platform) -> Vec<RunRecord> {
    let mut runs: Vec<RunRecord> = p
        .store
        .tenant(TEST_TENANT_ID)
        .runs_with_usage(Utc::now(), None, 1)
        .await
        .unwrap()
        .runs
        .into_iter()
        .map(|r| r.run)
        .collect();
    runs.sort_by_key(|r| r.started_at);
    runs
}

/// The one run that is not in `known`.
async fn newest_run(p: &Platform, known: &[&RunRecord]) -> RunRecord {
    let fresh: Vec<RunRecord> = all_runs(p)
        .await
        .into_iter()
        .filter(|r| known.iter().all(|k| k.run_id != r.run_id))
        .collect();
    assert_eq!(fresh.len(), 1, "exactly one new run: {fresh:?}");
    fresh.into_iter().next().unwrap()
}

fn trace_file(p: &Platform, run: &RunRecord) -> PathBuf {
    p.config
        .data_dir
        .join(run.trace_path.as_deref().expect("run has a trace path"))
}

/// The trace as raw JSON lines (asserting on the format, not on types).
fn trace_json(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn evs(lines: &[Value]) -> Vec<String> {
    lines
        .iter()
        .map(|l| l["ev"].as_str().unwrap().to_owned())
        .collect()
}

/// Waits until the trace at `path` has an event `ev`.
async fn wait_for_event(path: &Path, ev: &str) {
    for _ in 0..200 {
        if path.exists() && evs(&trace_json(path)).iter().any(|e| e == ev) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!(
        "no `{ev}` event in {}: {:?}",
        path.display(),
        std::fs::read_to_string(path).ok()
    );
}

fn agentsd_cli(p: &Platform, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_agentsd"))
        .arg("--config")
        .arg(p.dir.path().join("agents.toml"))
        .args(args)
        .env_remove("AGENTS_CONFIG")
        .env("NO_COLOR", "1")
        .output()
        .unwrap()
}

fn show_json(p: &Platform, run_id: &str) -> Value {
    let out = agentsd_cli(p, &["run", "show", run_id, "--json"]);
    assert!(
        out.status.success(),
        "run show failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

fn continue_target(key: &str) -> ConversationTarget {
    ConversationTarget::Continue {
        channel_kind: FakeChannel::KIND.into(),
        conversation_key: key.into(),
    }
}

// ------------------------------------------------- 每次執行保存過程追蹤

/// Scenario 多輪工具呼叫的追蹤 + 一般執行: two model calls with one bash call
/// in between are traced in order, and the run record says message /
/// reply / 2 calls with start and end times.
#[tokio::test]
async fn bash_run_is_traced_in_order_and_recorded() {
    let sandbox = FakeToolSandbox::new();
    sandbox.push_output(0, "ok\n");
    let p = platform(&default_agents(), None, sandbox).await;
    p.bind("chan-a", "agent-a").await;
    p.provider.push_response(tool_use_response(&[(
        "t1",
        "bash",
        json!({"command": "echo hi"}),
    )]));
    p.provider.push_response(text_response("done"));
    let reply = p.say("chan-a", "th1", "please run it").await;
    assert!(reply.contains("done"), "{reply}");

    let runs = all_runs(&p).await;
    assert_eq!(runs.len(), 1);
    let run = &runs[0];
    assert_eq!(run.trigger, TriggerKind::Message);
    assert_eq!(run.channel_kind.as_deref(), Some(FakeChannel::KIND));
    assert_eq!(run.result, RunResultKind::Reply);
    assert_eq!(run.model_calls, 2);
    let ended = run.ended_at.expect("an end time");
    assert!(ended >= run.started_at);
    assert_eq!(run.schedule_id, None);

    let lines = trace_json(&trace_file(&p, run));
    assert_eq!(
        evs(&lines),
        ["run_start", "model_call", "tool", "model_call", "run_end"]
    );
    assert!(lines.iter().all(|l| l["v"] == 1), "{lines:?}");
    let start = &lines[0];
    assert_eq!(start["run_id"], run.run_id.as_str());
    assert_eq!(start["trigger"], "message");
    assert_eq!(start["channel_kind"], FakeChannel::KIND);
    assert_eq!(start["model"], MODEL);
    assert_eq!(start["provider"], "anthropic");
    assert_eq!(start["source"], "platform");
    assert_eq!(lines[1]["n"], 1);
    assert_eq!(lines[2]["name"], "bash");
    assert_eq!(lines[2]["n"], 1);
    assert_eq!(lines[3]["n"], 2);
    let end = &lines[4];
    assert_eq!(end["result"], "reply");
    assert_eq!(end["model_calls"], 2);
    assert!(end["ms"].is_u64());
}

// ------------------------------------------------- 工具呼叫的追蹤內容

/// Scenario bash 工具: a 500-character command with 15 KB output is traced
/// with name, the first 200 characters of its arguments, ~15 KB result
/// size and timing, and no output text.
#[tokio::test]
async fn bash_tool_event_has_excerpt_and_size_but_no_output() {
    let sandbox = FakeToolSandbox::new();
    let output_marker = "OUTPUT-MARKER-q8w7";
    let output = format!("{output_marker}{}", "z".repeat(15 * 1024));
    sandbox.push_output(0, &output);
    let p = platform(&default_agents(), None, sandbox).await;
    p.bind("chan-a", "agent-a").await;
    let tail_marker = "TAILMARK";
    let command = format!(
        "echo {}{tail_marker}",
        "a".repeat(500 - 5 - tail_marker.len())
    );
    assert_eq!(command.chars().count(), 500);
    let input = json!({ "command": command });
    p.provider
        .push_response(tool_use_response(&[("t1", "bash", input.clone())]));
    p.provider.push_response(text_response("done"));
    p.say("chan-a", "th1", "go").await;

    let run = &all_runs(&p).await[0];
    let path = trace_file(&p, run);
    let lines = trace_json(&path);
    let tool = lines
        .iter()
        .find(|l| l["ev"] == "tool")
        .expect("tool event");
    assert_eq!(tool["name"], "bash");
    assert_eq!(tool["ok"], true);
    assert!(tool["ms"].is_u64());
    assert!(tool["truncated"].is_boolean());
    let excerpt = tool["input_excerpt"].as_str().unwrap();
    assert_eq!(excerpt.chars().count(), 200, "{excerpt}");
    let serialized = input.to_string();
    assert!(serialized.starts_with(excerpt));
    let size = tool["result_bytes"].as_u64().unwrap();
    assert!(
        (15 * 1024..=17 * 1024).contains(&size),
        "result size ~15 KB: {size}"
    );
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains(output_marker), "{text}");
    assert!(!text.contains("zzzzzzzz"), "{text}");
    assert!(!text.contains(tail_marker), "past the 200 chars: {text}");
}

// ------------------------------------------------- 模型呼叫的追蹤內容

/// Scenarios 各段大小 / provider 重試 / context editing 清除: the model call
/// event records the request segment sizes, the history count and images,
/// each attempt's usage with the retry count, and the applied edits.
#[tokio::test]
async fn model_call_event_records_sizes_attempts_and_edits() {
    let p = traced_platform().await;
    p.bind("chan-a", "agent-a").await;
    let mut first = text_response("first");
    first.usage = usage(1234, 56);
    first.usage.cache_creation_input_tokens = 7;
    first.usage.cache_read_input_tokens = 8;
    first.applied_edits = vec![agents_model::AppliedEdit {
        kind: "clear_tool_uses_20250919".into(),
        cleared_count: 3,
        cleared_input_tokens: 8000,
    }];
    // A transient failure, then success: two attempts, one retry.
    p.provider.push(agents_model::CreateOutcome {
        attempts: vec![usage(11, 0), first.usage],
        result: Ok(first),
    });
    p.say("chan-a", "th1", "hello").await;

    let run = &all_runs(&p).await[0];
    let lines = trace_json(&trace_file(&p, run));
    let call = lines
        .iter()
        .find(|l| l["ev"] == "model_call")
        .expect("model_call event");
    let req = &call["request"];
    for key in [
        "system_bytes",
        "tools_count",
        "tools_bytes",
        "summary_bytes",
        "history_messages",
        "history_bytes",
        "tool_result_bytes",
        "images",
    ] {
        assert!(req[key].is_u64(), "{key}: {req}");
    }
    assert!(req["context_editing"].is_boolean());
    assert!(req["system_bytes"].as_u64().unwrap() > 0);
    assert!(req["tools_count"].as_u64().unwrap() > 0);
    assert!(req["tools_bytes"].as_u64().unwrap() > 0);
    assert!(req["history_messages"].as_u64().unwrap() >= 1);
    assert_eq!(req["images"], 0);

    assert_eq!(call["retries"], 1);
    let attempts = call["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0]["input"], 11);
    assert_eq!(attempts[1]["input"], 1234);
    assert_eq!(attempts[1]["output"], 56);
    assert_eq!(attempts[1]["cache_write"], 7);
    assert_eq!(attempts[1]["cache_read"], 8);
    assert_eq!(call["stop_reason"], "end_turn");
    assert!(call["ms"].is_u64());

    let edits = call["applied_edits"].as_array().unwrap();
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0]["kind"], "clear_tool_uses_20250919");
    assert_eq!(edits[0]["cleared"], 3);
    assert_eq!(edits[0]["cleared_input_tokens"], 8000);
}

// --------------------------------- 執行後的壓縮 + 追蹤不含對話內容 + run show

const M_SYSTEM: &str = "SECRET-SYSTEM-k1j2";
const M_USER: &str = "SECRET-USER-h3g4";
const M_REPLY: &str = "SECRET-REPLY-f5d6";
const M_TOOL_OUT: &str = "SECRET-TOOLOUT-s7a8";
const M_SUMMARY: &str = "SECRET-SUMMARY-p9o0";
const M_TOOL_IN: &str = "SECRET-TOOLIN-i1u2";

/// Scenarios 執行後的壓縮 and 檢查追蹤 (security), then 查詢一次執行 on the
/// same real runs.
#[tokio::test]
async fn compaction_follows_run_end_and_traces_hold_no_content() {
    let agents = format!(
        "\n[[agent]]\nid = \"agent-a\"\nname = \"agent-a\"\ninstructions = \"You are A. {M_SYSTEM}\"\n"
    );
    let sandbox = FakeToolSandbox::new();
    sandbox.push_output(0, &format!("tool says {M_TOOL_OUT}\n"));
    let p = platform(&agents, Some(compaction()), sandbox).await;
    p.bind("chan-a", "agent-a").await;

    // Run 1: a bash call, then a reply.
    p.provider.push_response(tool_use_response(&[(
        "t1",
        "bash",
        json!({"command": format!("echo {M_TOOL_IN}")}),
    )]));
    p.provider
        .push_response(text_response(&format!("one {M_REPLY}")));
    p.say("chan-a", "th1", &format!("first {M_USER}")).await;
    let run1 = newest_run(&p, &[]).await;

    // Run 2: a long prompt, so the platform compacts run 1 afterwards.
    let mut big = text_response(&format!("two {M_REPLY}"));
    big.usage = usage(70_000, 10);
    p.provider.push_response(big);
    p.provider
        .push_response(text_response(&format!("summary {M_SUMMARY}")));
    p.say("chan-a", "th1", &format!("second {M_USER}")).await;
    let run2 = newest_run(&p, &[&run1]).await;
    let second_path = trace_file(&p, &run2);
    wait_for_event(&second_path, "compaction").await;
    // The event is written when the summary call returns; the summary is
    // stored a moment later, and run 3 must see it.
    let conversation = run2.conversation_id.expect("run 2 has a conversation");
    let agent_store = p
        .store
        .tenant(run2.tenant_id)
        .agent(run2.agent_key)
        .await
        .unwrap();
    let mut stored = false;
    for _ in 0..200 {
        if agent_store
            .latest_usable_compaction(conversation)
            .await
            .unwrap()
            .is_some()
        {
            stored = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(stored, "the summary was never stored");
    let second = trace_json(&second_path);
    let names = evs(&second);
    let end_at = names.iter().position(|e| e == "run_end").unwrap();
    let comp_at = names.iter().position(|e| e == "compaction").unwrap();
    assert!(comp_at > end_at, "{names:?}");
    assert_eq!(names[0], "run_start");
    let comp = &second[comp_at];
    assert!(comp["ok"].is_boolean());
    assert!(comp["attempts"].as_array().is_some_and(|a| !a.is_empty()));

    // Run 3: the summary is sent with the request.
    p.provider
        .push_response(text_response(&format!("three {M_REPLY}")));
    p.say("chan-a", "th1", &format!("third {M_USER}")).await;
    let reqs = p.requests();
    let sent: String = reqs
        .iter()
        .map(|r| format!("{:?}{}", r.system, messages_json(r)))
        .collect();
    for m in [M_SYSTEM, M_USER, M_REPLY, M_TOOL_OUT, M_SUMMARY, M_TOOL_IN] {
        assert!(sent.contains(m), "{m} never reached the model");
    }

    let run3 = newest_run(&p, &[&run1, &run2]).await;
    let runs = [run1, run2, run3];
    let third = trace_json(&trace_file(&p, &runs[2]));
    let call = third.iter().find(|l| l["ev"] == "model_call").unwrap();
    assert!(call["request"]["summary_bytes"].as_u64().unwrap() > 0);

    let mut all = String::new();
    for run in &runs {
        all.push_str(&std::fs::read_to_string(trace_file(&p, run)).unwrap());
    }
    for m in [
        M_SYSTEM,
        M_USER,
        M_REPLY,
        M_TOOL_OUT,
        M_SUMMARY,
        "You are A",
    ] {
        assert!(!all.contains(m), "{m} leaked into a trace:\n{all}");
    }
    // The tool argument excerpt is the one exception, and only there.
    let mut excerpt_hits = 0;
    for line in all.lines() {
        let v: Value = serde_json::from_str(line).unwrap();
        if line.contains(M_TOOL_IN) {
            assert_eq!(v["ev"], "tool", "{line}");
            assert!(v["input_excerpt"].as_str().unwrap().contains(M_TOOL_IN));
            excerpt_hits += 1;
        }
    }
    assert_eq!(excerpt_hits, 1);

    // 查詢一次執行: `run show` on run 2 lists the model call, run end and
    // the compaction; usage comes from the usage records.
    let run_id = runs[1].run_id.clone();
    let doc = show_json(&p, &run_id);
    assert_eq!(doc["trace_status"], "ok");
    assert_eq!(doc["run"]["run_id"], run_id.as_str());
    let trace = doc["trace"].as_array().unwrap();
    let trace_evs: Vec<&str> = trace.iter().map(|e| e["ev"].as_str().unwrap()).collect();
    assert!(trace_evs.contains(&"compaction"), "{trace_evs:?}");
    let usage_rows = doc["usage"].as_array().unwrap();
    assert!(usage_rows.len() >= 2, "turn + compaction usage: {doc}");
    let doc_text = doc.to_string();
    for m in [M_SYSTEM, M_USER, M_REPLY, M_TOOL_OUT, M_SUMMARY] {
        assert!(!doc_text.contains(m), "{m} in run show: {doc_text}");
    }

    // Text output of run 1: model calls, the bash tool, then totals.
    let out = agentsd_cli(&p, &["run", "show", &runs[0].run_id]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(text.contains("bash"), "{text}");
    assert!(text.to_lowercase().contains("cost"), "a cost total: {text}");
    for m in [M_SYSTEM, M_USER, M_REPLY, M_TOOL_OUT, M_SUMMARY] {
        assert!(!text.contains(m), "{m} in run show text: {text}");
    }
}

// ------------------------------------------------- 紀錄不含內容

/// Scenario 紀錄不含內容: the run record (as `run show --json` prints it)
/// holds ids, times, result and counts only.
#[tokio::test]
async fn run_record_has_no_message_or_reply_text() {
    let p = traced_platform().await;
    p.bind("chan-a", "agent-a").await;
    p.provider
        .push_response(text_response(&format!("r {M_REPLY}")));
    p.say("chan-a", "th1", &format!("u {M_USER}")).await;
    let run = &all_runs(&p).await[0];
    let doc = show_json(&p, &run.run_id);
    let record = doc["run"].to_string();
    assert!(!record.contains(M_USER), "{record}");
    assert!(!record.contains(M_REPLY), "{record}");
    let debug = format!("{run:?}");
    assert!(
        !debug.contains(M_USER) && !debug.contains(M_REPLY),
        "{debug}"
    );
}

// ------------------------------------------------- 額度用盡 / 排程

/// Scenario 額度用盡未呼叫模型: a message-triggered run with the quota used
/// up has a record with result quota exhausted and 0 model calls.
#[tokio::test]
async fn quota_exhausted_message_run_is_recorded_with_zero_calls() {
    let p = traced_platform().await;
    p.bind("chan-a", "agent-a").await;
    p.store
        .operator()
        .set_monthly_quota(TEST_TENANT_ID, Some(0))
        .await
        .unwrap();
    p.assembly
        .runner
        .handle_tenant_event(TenantEvent::LimitsChanged {
            tenant_id: TEST_TENANT_ID,
        })
        .await;
    p.assembly
        .chat
        .handle_for(TEST_TENANT_ID, message("chan-a", "th1", "hello"))
        .await;
    assert_eq!(p.provider.request_count(), 0);
    let runs = all_runs(&p).await;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].result, RunResultKind::QuotaExhausted);
    assert_eq!(runs[0].model_calls, 0);
    assert_eq!(runs[0].trigger, TriggerKind::Message);
    assert!(runs[0].ended_at.is_some());
}

/// Scenario 排程觸發: a run fired by the "每日摘要" schedule names it.
#[tokio::test]
async fn scheduled_run_points_at_its_schedule() {
    let p = traced_platform().await;
    let schedule = p.add_schedule("agent-a", "chan-s", "每日摘要").await;
    p.provider.push_response(text_response("summary"));
    p.run_schedule_now("agent-a", schedule).await;
    let runs = all_runs(&p).await;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].trigger, TriggerKind::Schedule);
    assert_eq!(runs[0].schedule_id, Some(schedule));
    let lines = trace_json(&trace_file(&p, &runs[0]));
    assert_eq!(lines[0]["ev"], "run_start");
    assert_eq!(lines[0]["trigger"], "schedule");
    assert_eq!(lines[0]["schedule_id"], schedule.to_string());
    let doc = show_json(&p, &runs[0].run_id);
    assert_eq!(doc["run"]["schedule_id"], schedule.to_string());
}

// ------------------------------------------------- 中斷的執行

/// Scenario 平台重啟: a run still in progress when the platform goes away
/// is marked interrupted when the platform starts again.
#[tokio::test]
async fn run_in_progress_is_interrupted_after_restart() {
    let p = traced_platform().await;
    p.provider.push_hang();
    let runner = p.assembly.runner.clone();
    let key = p.agent("agent-a").key;
    let task = tokio::spawn(async move {
        runner
            .run_agent(
                TEST_TENANT_ID,
                key,
                continue_target("c-hang"),
                "hi".into(),
                MessageContext::default(),
            )
            .await
    });
    let mut running = None;
    for _ in 0..200 {
        let runs = all_runs(&p).await;
        if let Some(r) = runs.first()
            && p.provider.request_count() > 0
        {
            running = Some(r.clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let running = running.expect("the run started");
    assert_eq!(running.result, RunResultKind::Running);

    // "The process ends": the hanging run never finishes. Start again on
    // the same data directory.
    let Platform { dir, .. } = p;
    let p2 = Platform::with(Options {
        dir: Some(dir),
        ..Options::default()
    })
    .await;
    let record = p2
        .store
        .operator()
        .get_run(&running.run_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.result, RunResultKind::Interrupted);
    assert!(record.ended_at.is_some());
    assert!(!task.is_finished());
    task.abort();
}

// ------------------------------------------------- 追蹤失敗不影響執行

#[derive(Clone, Default)]
struct LogCapture(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogCapture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Scenario 磁碟已滿: the trace cannot be written (its directory cannot be
/// created); the run still replies, usage and the run record are kept and
/// the log has a warning.
#[tokio::test]
async fn unwritable_trace_does_not_affect_the_run() {
    let p = traced_platform().await;
    p.bind("chan-a", "agent-a").await;
    // `runs` is a file: no trace directory can be created under it.
    std::fs::write(p.config.data_dir.join("runs"), b"not a directory").unwrap();

    let capture = LogCapture::default();
    let sink = capture.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_ansi(false)
        .with_writer(move || sink.clone())
        .finish();
    agents_core::testing::ensure_log_capture();
    let guard = tracing::subscriber::set_default(subscriber);
    p.provider
        .push_response(tool_use_response(&[("t1", "nope", json!({}))]));
    p.provider.push_response(text_response("still answering"));
    let reply = p.say("chan-a", "th1", "hello").await;
    drop(guard);
    assert!(reply.contains("still answering"), "{reply}");

    let runs = all_runs(&p).await;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].result, RunResultKind::Reply);
    assert_eq!(runs[0].model_calls, 2);
    let usage = p.store.operator().run_usage(&runs[0].run_id).await.unwrap();
    assert_eq!(usage.len(), 2, "usage recorded as usual");
    let logs = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert!(logs.contains("WARN"), "a warning in the log: {logs}");
    assert!(
        logs.to_lowercase().contains("trace"),
        "the warning is about the trace: {logs}"
    );
}

// ------------------------------------------------- 刪除 Agent 或租戶

async fn one_traced_run(p: &Platform, channel: &str, agent: &str) -> RunRecord {
    p.bind(channel, agent).await;
    p.provider.push_response(text_response("hi"));
    p.say(channel, "th", "hello").await;
    let key = p.agent(agent).key;
    all_runs(p)
        .await
        .into_iter()
        .rfind(|r| r.agent_key == key)
        .unwrap()
}

/// Scenario 刪除 Agent: deleting `agent-a` deletes all of its traces; its
/// run records and usage stay; other agents' traces stay.
#[tokio::test]
async fn deleting_an_agent_deletes_its_traces_only() {
    let p = traced_platform().await;
    let a = one_traced_run(&p, "chan-a", "agent-a").await;
    let b = one_traced_run(&p, "chan-b", "agent-b").await;
    let a_file = trace_file(&p, &a);
    let b_file = trace_file(&p, &b);
    assert!(a_file.exists() && b_file.exists());

    let key = p.agent("agent-a").key;
    assert!(
        p.assembly
            .directory
            .delete(TEST_TENANT_ID, key)
            .await
            .unwrap()
    );
    let agent_dir = p
        .config
        .data_dir
        .join("runs")
        .join(TEST_TENANT_ID.to_string())
        .join(key.to_string());
    assert!(!agent_dir.exists(), "agent traces deleted");
    assert!(!a_file.exists());
    assert!(b_file.exists(), "other agents keep theirs");

    let op = p.store.operator();
    let record = op.get_run(&a.run_id).await.unwrap().expect("record kept");
    assert_eq!(record.result, RunResultKind::Reply);
    assert!(!op.run_usage(&a.run_id).await.unwrap().is_empty());

    // run show: the trace is gone although within retention.
    let doc = show_json(&p, &a.run_id);
    assert_eq!(doc["trace_status"], "missing");
    assert!(doc["trace"].is_null());
    assert!(!doc["usage"].as_array().unwrap().is_empty());
}

/// Deleting the tenant deletes every trace of the tenant; the run records
/// are kept like usage.
#[tokio::test]
async fn deleting_the_tenant_deletes_its_traces() {
    let p = traced_platform().await;
    let a = one_traced_run(&p, "chan-a", "agent-a").await;
    let b = one_traced_run(&p, "chan-b", "agent-b").await;
    let tenant_dir = p
        .config
        .data_dir
        .join("runs")
        .join(TEST_TENANT_ID.to_string());
    assert!(tenant_dir.exists());

    p.store
        .tenant(TEST_TENANT_ID)
        .delete_tenant()
        .await
        .unwrap();
    p.assembly
        .runner
        .handle_tenant_event(TenantEvent::Deleted {
            tenant_id: TEST_TENANT_ID,
        })
        .await;
    assert!(!tenant_dir.exists(), "tenant traces deleted");
    let op = p.store.operator();
    for run in [&a, &b] {
        assert!(
            op.get_run(&run.run_id).await.unwrap().is_some(),
            "run record kept after the tenant is deleted"
        );
        assert!(!op.run_usage(&run.run_id).await.unwrap().is_empty());
    }
}
