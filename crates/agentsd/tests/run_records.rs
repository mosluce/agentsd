//! run-cost-trace 4.1-4.3: every run of an existing agent gets a run
//! record closed exactly once, with a trace file when traces are on; a
//! restart marks runs left `running` as interrupted.

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;

use agents_agent_loop::testing::{text_response, tool_use_response};
use agents_agent_loop::trace::{TraceEvent, TraceLine};
use agents_agent_loop::{ConversationTarget, MessageContext};
use agents_core::testing::{FakeChannel, TEST_TENANT_ID};
use agents_core::{AgentKey, RunId};
use agents_store::{NewRun, RunRecord, RunResultKind, Store, TriggerKind};
use agents_tenancy::TenantEvent;
use agentsd::runner::RunKind;
use chrono::Utc;
use common::*;
use serde_json::json;

async fn runs(p: &Platform) -> Vec<RunRecord> {
    p.store
        .tenant(TEST_TENANT_ID)
        .runs_with_usage(Utc::now(), None, 1)
        .await
        .unwrap()
        .runs
        .into_iter()
        .map(|r| r.run)
        .collect()
}

fn trace_lines(p: &Platform, run: &RunRecord) -> Vec<TraceLine> {
    let rel = run.trace_path.as_deref().expect("the run has a trace path");
    let text = std::fs::read_to_string(p.config.data_dir.join(rel)).unwrap();
    text.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn ev_name(e: &TraceEvent) -> &'static str {
    match e {
        TraceEvent::RunStart(_) => "run_start",
        TraceEvent::ModelCall(_) => "model_call",
        TraceEvent::Tool(_) => "tool",
        TraceEvent::QuotaStop(_) => "quota_stop",
        TraceEvent::RunEnd(_) => "run_end",
        TraceEvent::Compaction(_) => "compaction",
        TraceEvent::CompactionSkipped(_) => "compaction_skipped",
    }
}

/// 4.1: a chat run is recorded as a message run with its channel, result,
/// model calls and conversation, and its trace runs from `run_start` to
/// `run_end`.
#[tokio::test]
async fn chat_run_is_recorded_and_traced() {
    let p = Platform::new().await;
    p.assembly
        .runner
        .enable_run_traces(p.config.data_dir.clone());
    p.bind("chan-a", "agent-a").await;
    p.provider.push_response(tool_use_response(&[(
        "t1",
        "no_such_tool",
        json!({"x": 1}),
    )]));
    p.provider.push_response(text_response("done"));
    p.say("chan-a", "t1", "hello").await;

    let all = runs(&p).await;
    assert_eq!(all.len(), 1);
    let run = &all[0];
    assert_eq!(run.trigger, TriggerKind::Message);
    assert_eq!(run.channel_kind.as_deref(), Some(FakeChannel::KIND));
    assert_eq!(run.result, RunResultKind::Reply);
    assert_eq!(run.model_calls, 2);
    assert!(run.ended_at.is_some());
    assert!(run.conversation_id.is_some());
    assert_eq!(
        run.agent_slug.as_ref().map(ToString::to_string).as_deref(),
        Some("agent-a")
    );
    let rel = run.trace_path.as_deref().unwrap();
    assert!(rel.starts_with(&format!(
        "runs/{TEST_TENANT_ID}/{}/",
        p.agent("agent-a").key
    )));
    assert!(rel.ends_with(&format!("{}.jsonl", run.run_id)));

    let lines = trace_lines(&p, run);
    assert!(lines.iter().all(|l| l.v == 1));
    let names: Vec<_> = lines.iter().map(|l| ev_name(&l.event)).collect();
    assert_eq!(
        names,
        ["run_start", "model_call", "tool", "model_call", "run_end"]
    );
    let TraceEvent::RunStart(start) = &lines[0].event else {
        unreachable!()
    };
    assert_eq!(start.run_id, run.run_id);
    assert_eq!(start.trigger, "message");
    assert_eq!(start.channel_kind.as_deref(), Some(FakeChannel::KIND));
    assert_eq!(start.model, MODEL);
    assert_eq!(start.provider, "anthropic");
    assert_eq!(start.source, "platform");
    assert_eq!(start.effort.as_deref(), Some("medium"));
    assert_eq!(start.limits.timeout_s, 60);
    let TraceEvent::RunEnd(end) = &lines[4].event else {
        unreachable!()
    };
    assert_eq!(end.result, "reply");
    assert_eq!(end.model_calls, 2);
}

/// 4.1: a run refused because the quota is used up has a record with
/// `quota_exhausted` and no model calls (and a closed trace).
#[tokio::test]
async fn quota_exhausted_run_is_recorded_without_model_calls() {
    let p = Platform::new().await;
    p.assembly
        .runner
        .enable_run_traces(p.config.data_dir.clone());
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
    let agent = p.agent("agent-a");
    let out = p
        .assembly
        .runner
        .run_agent_as(
            TEST_TENANT_ID,
            agent.key,
            ConversationTarget::Continue {
                channel_kind: FakeChannel::KIND.into(),
                conversation_key: "c1".into(),
            },
            "hi".into(),
            MessageContext::default(),
            RunKind::Scheduled,
        )
        .await;
    assert!(matches!(
        out.result,
        agents_agent_loop::RunResult::QuotaExhausted { .. }
    ));
    assert_eq!(p.provider.request_count(), 0);

    let all = runs(&p).await;
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].result, RunResultKind::QuotaExhausted);
    assert_eq!(all[0].model_calls, 0);
    assert!(all[0].ended_at.is_some());
    // No requesting user and no schedule key: the trigger is unknown.
    assert_eq!(all[0].trigger, TriggerKind::Unknown);
    let names: Vec<_> = trace_lines(&p, &all[0])
        .iter()
        .map(|l| ev_name(&l.event))
        .collect();
    assert_eq!(names, ["run_start", "run_end"]);
}

/// 4.1: a disabled agent's run is recorded as stopped; a run of an agent
/// that does not exist has no record.
#[tokio::test]
async fn refused_runs_are_closed_and_unknown_agents_have_no_record() {
    let p = Platform::new().await;
    let agent = p.agent("agent-a");
    p.assembly
        .directory
        .set_disabled(TEST_TENANT_ID, agent.key, true)
        .await
        .unwrap();
    let target = || ConversationTarget::Continue {
        channel_kind: FakeChannel::KIND.into(),
        conversation_key: "c1".into(),
    };
    let runner = &p.assembly.runner;
    runner
        .run_agent(
            TEST_TENANT_ID,
            agent.key,
            target(),
            "hi".into(),
            MessageContext::default(),
        )
        .await;
    runner
        .run_agent(
            TEST_TENANT_ID,
            AgentKey::random(),
            target(),
            "hi".into(),
            MessageContext::default(),
        )
        .await;
    let all = runs(&p).await;
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].agent_key, agent.key);
    assert_eq!(all[0].result, RunResultKind::Stopped);
    assert_eq!(all[0].model_calls, 0);
}

/// 4.1: a scheduled run names the schedule that fired.
#[tokio::test]
async fn scheduled_run_records_its_schedule() {
    let p = Platform::new().await;
    p.assembly
        .runner
        .enable_run_traces(p.config.data_dir.clone());
    let schedule = p.add_schedule("agent-a", "chan-s", "daily summary").await;
    p.provider.push_response(text_response("summary"));
    p.run_schedule_now("agent-a", schedule).await;

    let all = runs(&p).await;
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].trigger, TriggerKind::Schedule);
    assert_eq!(all[0].schedule_id, Some(schedule));
    assert_eq!(all[0].result, RunResultKind::Reply);
    assert_eq!(all[0].model_calls, 1);
    let TraceEvent::RunStart(start) = &trace_lines(&p, &all[0])[0].event else {
        panic!("the trace starts with run_start")
    };
    assert_eq!(start.trigger, "schedule");
    assert_eq!(start.schedule_id, Some(schedule.to_string()));
}

/// 4.3: without traces (`[trace] enabled = false` never enables them) the
/// run record is written and no trace file is created.
#[tokio::test]
async fn traces_off_still_records_runs_but_writes_no_file() {
    let p = Platform::new().await;
    p.bind("chan-a", "agent-a").await;
    p.provider.push_response(text_response("hi"));
    p.say("chan-a", "t1", "hello").await;

    let all = runs(&p).await;
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].result, RunResultKind::Reply);
    assert_eq!(all[0].model_calls, 1);
    assert_eq!(all[0].trace_path, None);
    assert!(!p.config.data_dir.join("runs").exists());
}

/// 4.3: `[trace] enabled` defaults to true and `agentsd run` enables traces
/// from it; `false` is read from the file.
#[test]
fn trace_config_switch() {
    let dir = tempfile::tempdir().unwrap();
    for (extra, enabled) in [("", true), ("\n[trace]\nenabled = false\n", false)] {
        let path = dir.path().join("agents.toml");
        std::fs::write(&path, config_text(dir.path(), extra, "")).unwrap();
        let config = agents_core::config::Config::load(&path).unwrap();
        assert_eq!(config.trace.enabled, enabled);
    }
}

/// 4.2: starting the platform marks runs a previous process left
/// `running` as interrupted; finished runs are untouched.
#[tokio::test]
async fn startup_marks_leftover_running_runs_interrupted() {
    let dir = tempfile::tempdir().unwrap();
    let left = RunId::new();
    let done = RunId::new();
    {
        let store = Store::open(dir.path().join("agents.db")).await.unwrap();
        let tenant = store.tenant(TEST_TENANT_ID);
        for run_id in [left, done] {
            tenant
                .start_agent_run(&NewRun {
                    run_id,
                    agent_key: AgentKey::random(),
                    conversation_id: None,
                    channel_kind: Some("discord".into()),
                    trigger: TriggerKind::Message,
                    schedule_id: None,
                    trace_path: None,
                })
                .await
                .unwrap();
        }
        tenant
            .finish_agent_run(done, RunResultKind::Reply, 3)
            .await
            .unwrap();
    }
    let p = Platform::with(Options {
        dir: Some(dir),
        ..Options::default()
    })
    .await;
    let op = p.store.operator();
    let left = op.get_run(&left.to_string()).await.unwrap().unwrap();
    assert_eq!(left.result, RunResultKind::Interrupted);
    assert!(left.ended_at.is_some());
    let done = op.get_run(&done.to_string()).await.unwrap().unwrap();
    assert_eq!(done.result, RunResultKind::Reply);
    assert_eq!(done.model_calls, 3);
}
