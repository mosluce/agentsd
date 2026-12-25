//! Blind acceptance tests (line-history-window), written from the spec delta
//! (line-channel 「群組對話延續與重置」) and design D1/D2 only.
//!
//! Each test seeds a conversation with plain runs through a loop WITHOUT a
//! window, then drives the final run through a second loop (same store)
//! that has `with_history_window(..)`, and asserts on the `messages` the
//! provider receives.

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::sync::Arc;

use agents_agent_loop::testing::{text_response, tool_use_response};
use agents_agent_loop::{AgentLoop, ConversationTarget};
use agents_core::RunId;
use agents_core::config::CompactionConfig;
use agents_core::tool::ToolOutput;
use agents_model::MessagesRequest;
use agents_store::{CompactionKind, ConversationId, NewCompaction};
use common::{CallLog, Harness, RecordingTool};
use serde_json::{Value, json};

const SUMMARY_PREFIX: &str = "[先前對話摘要]\n";
const SUMMARY: &str = "SUMMARY-HW-xyz";

fn target(kind: &str, key: &str) -> ConversationTarget {
    ConversationTarget::Continue {
        channel_kind: kind.into(),
        conversation_key: key.into(),
    }
}

/// Compaction is enabled (so stored summaries are used) but never
/// triggers.
fn compaction() -> Option<CompactionConfig> {
    Some(CompactionConfig {
        enabled: true,
        trigger_prompt_tokens: 1_000_000_000,
        keep_recent_runs: 1,
        max_tokens: 4096,
        // Not about the benefit gate (compaction-summary-size D2).
        min_summarized_tokens: 0,
        ..Default::default()
    })
}

fn plain_loop(h: &Harness) -> AgentLoop {
    h.agent_loop().with_compaction(compaction())
}

fn windowed(h: &Harness, kind: &str, runs: usize) -> AgentLoop {
    plain_loop(h).with_history_window(kind, runs)
}

fn q(i: usize) -> String {
    format!("ASK-{i:02}-end")
}

fn a(i: usize) -> String {
    format!("ANS-{i:02}-end")
}

async fn drive(
    h: &Harness,
    l: &AgentLoop,
    kind: &str,
    key: &str,
    text: &str,
    tools: Vec<Arc<dyn agents_core::tool::Tool>>,
) -> Option<ConversationId> {
    let out = l
        .run(h.input_with(RunId::new(), target(kind, key), text, tools))
        .await;
    assert!(out.result.is_success(), "{:?}", out.result);
    out.conversation_id
}

/// Runs `from..=to` as plain Q&A runs (one text answer each).
async fn seed(
    h: &Harness,
    l: &AgentLoop,
    kind: &str,
    key: &str,
    from: usize,
    to: usize,
) -> Option<ConversationId> {
    let mut conv = None;
    for i in from..=to {
        h.provider.push_response(text_response(&a(i)));
        conv = drive(h, l, kind, key, &q(i), vec![]).await;
    }
    conv
}

fn all(r: &MessagesRequest) -> String {
    serde_json::to_string(&Value::Array(r.messages.clone())).unwrap()
}

fn has(r: &MessagesRequest, needle: &str) -> bool {
    all(r).contains(needle)
}

fn has_summary(r: &MessagesRequest) -> bool {
    has(r, SUMMARY_PREFIX) || has(r, SUMMARY)
}

fn last_request(h: &Harness) -> MessagesRequest {
    h.provider.requests().into_iter().last().unwrap()
}

/// Asserts the request holds the questions of exactly `present` among
/// `1..=max`.
fn assert_runs(r: &MessagesRequest, present: &[usize], max: usize) {
    for i in 1..=max {
        assert_eq!(
            has(r, &q(i)),
            present.contains(&i),
            "question {i} presence: {}",
            all(r)
        );
    }
}

fn roles_alternate(r: &MessagesRequest) {
    assert_eq!(r.messages[0]["role"], "user", "{}", all(r));
    for w in r.messages.windows(2) {
        assert_ne!(w[0]["role"], w[1]["role"], "{}", all(r));
    }
}

async fn insert_summary(h: &Harness, conv: ConversationId, through_seq: u32) {
    h.store
        .tenant(h.agent.tenant_id)
        .agent(h.agent.key)
        .await
        .unwrap()
        .insert_compaction(&NewCompaction {
            conversation_id: conv,
            through_seq,
            kind: CompactionKind::Platform,
            block: json!({"type": "text", "text": SUMMARY}),
            model: common::MODEL.into(),
            prompt_tokens_before: 90_000,
            trigger: agents_store::CompactionTrigger::Threshold,
            prefix_read_at: None,
            kept_tool_results: None,
        })
        .await
        .unwrap();
}

/// seq of the last message of the first `n` plain runs (2 messages each,
/// seq starts at 1).
fn through_of_runs(n: usize) -> u32 {
    (n * 2) as u32
}

// ============================================================ 超過 10 次問答

#[tokio::test]
async fn twelve_prior_runs_window_ten_sends_runs_4_to_13_and_db_keeps_all() {
    let h = Harness::new().await;
    let conv = seed(&h, &plain_loop(&h), "line", "g1", 1, 12)
        .await
        .unwrap();
    let before = h.history(conv).await;
    assert_eq!(before.len(), 24);

    let l = windowed(&h, "line", 10);
    h.provider.push_response(text_response(&a(13)));
    let c2 = drive(&h, &l, "line", "g1", &q(13), vec![]).await.unwrap();
    assert_eq!(c2, conv);

    let r = last_request(&h);
    assert_runs(&r, &(4..=13).collect::<Vec<_>>(), 13);
    for i in 4..=12 {
        assert!(has(&r, &a(i)), "answer {i} missing: {}", all(&r));
    }
    for i in 1..=3 {
        assert!(!has(&r, &a(i)), "answer {i} must be dropped");
    }
    // 9 completed runs * 2 + the new question
    assert_eq!(r.messages.len(), 19, "{}", all(&r));
    roles_alternate(&r);

    let after = h.history(conv).await;
    assert_eq!(after.len(), 26, "DB keeps all 13 runs");
    assert_eq!(after[..24], before[..], "stored history unchanged");
}

#[tokio::test]
async fn at_or_under_window_everything_is_sent() {
    let h = Harness::new().await;
    // 9 prior + current = exactly 10 runs
    seed(&h, &plain_loop(&h), "line", "g2", 1, 9).await;
    let l = windowed(&h, "line", 10);
    h.provider.push_response(text_response(&a(10)));
    drive(&h, &l, "line", "g2", &q(10), vec![]).await;
    let r = last_request(&h);
    assert_runs(&r, &(1..=10).collect::<Vec<_>>(), 10);
    assert_eq!(r.messages.len(), 19);
}

// ============================================ 進行中的 run 使用多次 tool

#[tokio::test]
async fn multi_tool_run_keeps_question_and_all_tool_round_trips_in_every_call() {
    let h = Harness::new().await;
    seed(&h, &plain_loop(&h), "line", "g3", 1, 3).await;

    let log: CallLog = Default::default();
    let tool = RecordingTool::new("probe", &log, |_| ToolOutput::ok("TOOL-OUT")).arc();
    // window 2: current run + one earlier run.
    let l = windowed(&h, "line", 2);
    for k in 1..=3 {
        h.provider.push_response(tool_use_response(&[(
            &format!("tu{k}"),
            "probe",
            json!({}),
        )]));
    }
    h.provider.push_response(text_response("FINAL"));
    drive(&h, &l, "line", "g3", &q(4), vec![tool]).await;

    let reqs = h.provider.requests();
    let calls = &reqs[reqs.len() - 4..];
    for (n, r) in calls.iter().enumerate() {
        assert!(has(r, &q(4)), "call {n} lost the question: {}", all(r));
        assert!(!has(r, &q(1)) && !has(r, &q(2)), "call {n}: {}", all(r));
        assert!(has(r, &q(3)) && has(r, &a(3)), "call {n}: {}", all(r));
        for k in 1..=n {
            assert!(has(r, &format!("tu{k}")), "call {n} missing tu{k}");
        }
        let results = all(r).matches("\"type\":\"tool_result\"").count();
        assert_eq!(results, n, "call {n}: {}", all(r));
        roles_alternate(r);
    }
}

#[tokio::test]
async fn dropped_run_with_tool_use_leaves_no_orphan_tool_result() {
    let h = Harness::new().await;
    let l0 = plain_loop(&h);
    let log: CallLog = Default::default();
    let tool = RecordingTool::new("probe", &log, |_| ToolOutput::ok("TOOL-OUT")).arc();
    // run 1 uses a tool, runs 2 and 3 are plain.
    h.provider
        .push_response(tool_use_response(&[("old1", "probe", json!({}))]));
    h.provider.push_response(text_response(&a(1)));
    drive(&h, &l0, "line", "g4", &q(1), vec![tool]).await;
    seed(&h, &l0, "line", "g4", 2, 3).await;

    // window 3: runs 2..=4 (run 1 dropped entirely)
    let l = windowed(&h, "line", 3);
    h.provider.push_response(text_response(&a(4)));
    drive(&h, &l, "line", "g4", &q(4), vec![]).await;
    let r = last_request(&h);
    assert!(!has(&r, &q(1)) && !has(&r, "old1"), "{}", all(&r));
    assert!(!has(&r, "tool_result"), "{}", all(&r));
    assert!(has(&r, &q(2)) && has(&r, &q(4)));
    roles_alternate(&r);
}

// ============================================ 摘要與視窗之間有斷層

#[tokio::test]
async fn summary_with_gap_before_window_is_not_sent() {
    let h = Harness::new().await;
    // summary covers runs 1..=2; 12 more runs accumulate (3..=14); new = 15
    let conv = seed(&h, &plain_loop(&h), "line", "g5", 1, 14)
        .await
        .unwrap();
    insert_summary(&h, conv, through_of_runs(2)).await;

    let l = windowed(&h, "line", 10);
    h.provider.push_response(text_response(&a(15)));
    drive(&h, &l, "line", "g5", &q(15), vec![]).await;
    let r = last_request(&h);
    assert!(!has_summary(&r), "gap: no summary: {}", all(&r));
    // window = runs 6..=15
    assert_runs(&r, &(6..=15).collect::<Vec<_>>(), 15);
    roles_alternate(&r);
}

// ============================================ 摘要與視窗相接

#[tokio::test]
async fn summary_adjacent_to_window_is_sent_with_following_runs() {
    let h = Harness::new().await;
    let conv = seed(&h, &plain_loop(&h), "line", "g6", 1, 11)
        .await
        .unwrap();
    // summary covers runs 1..=8; runs 9..=11 follow; the new question is run 12
    insert_summary(&h, conv, through_of_runs(8)).await;

    let l = windowed(&h, "line", 10);
    h.provider.push_response(text_response(&a(12)));
    drive(&h, &l, "line", "g6", &q(12), vec![]).await;
    let r = last_request(&h);
    assert!(has(&r, SUMMARY), "summary expected: {}", all(&r));
    assert_runs(&r, &(9..=12).collect::<Vec<_>>(), 12);
    // summary leads
    assert!(all(&r).find(SUMMARY).unwrap() < all(&r).find(&q(9)).unwrap());
    roles_alternate(&r);
}

#[tokio::test]
async fn summary_exactly_touching_window_start_is_kept() {
    let h = Harness::new().await;
    // 11 prior runs + new = 12; window 10 starts at run 3; summary covers 1..=2
    let conv = seed(&h, &plain_loop(&h), "line", "g7", 1, 11)
        .await
        .unwrap();
    insert_summary(&h, conv, through_of_runs(2)).await;
    let l = windowed(&h, "line", 10);
    h.provider.push_response(text_response(&a(12)));
    drive(&h, &l, "line", "g7", &q(12), vec![]).await;
    let r = last_request(&h);
    assert!(has(&r, SUMMARY), "adjacent summary kept: {}", all(&r));
    assert_runs(&r, &(3..=12).collect::<Vec<_>>(), 12);
}

// ============================================ 不限制

#[tokio::test]
async fn window_zero_sends_full_history() {
    let h = Harness::new().await;
    seed(&h, &plain_loop(&h), "line", "g8", 1, 12).await;
    let l = windowed(&h, "line", 0);
    h.provider.push_response(text_response(&a(13)));
    drive(&h, &l, "line", "g8", &q(13), vec![]).await;
    let r = last_request(&h);
    assert_runs(&r, &(1..=13).collect::<Vec<_>>(), 13);
    assert_eq!(r.messages.len(), 25);
}

#[tokio::test]
async fn window_zero_with_summary_sends_summary_plus_following() {
    let h = Harness::new().await;
    let conv = seed(&h, &plain_loop(&h), "line", "g9", 1, 12)
        .await
        .unwrap();
    insert_summary(&h, conv, through_of_runs(2)).await;
    let l = windowed(&h, "line", 0);
    h.provider.push_response(text_response(&a(13)));
    drive(&h, &l, "line", "g9", &q(13), vec![]).await;
    let r = last_request(&h);
    assert!(has(&r, SUMMARY));
    assert_runs(&r, &(3..=13).collect::<Vec<_>>(), 13);
}

// ============================================ Discord 不受影響

#[tokio::test]
async fn discord_is_unaffected_while_line_has_a_window() {
    let h = Harness::new().await;
    seed(&h, &plain_loop(&h), "discord", "ch1", 1, 15).await;
    let l = windowed(&h, "line", 10);
    h.provider.push_response(text_response(&a(16)));
    drive(&h, &l, "discord", "ch1", &q(16), vec![]).await;
    let r = last_request(&h);
    assert_runs(&r, &(1..=16).collect::<Vec<_>>(), 16);
    assert_eq!(r.messages.len(), 31);
}

#[tokio::test]
async fn discord_with_summary_unaffected_by_line_window() {
    let h = Harness::new().await;
    let conv = seed(&h, &plain_loop(&h), "discord", "ch2", 1, 15)
        .await
        .unwrap();
    insert_summary(&h, conv, through_of_runs(2)).await;
    let l = windowed(&h, "line", 10);
    h.provider.push_response(text_response(&a(16)));
    drive(&h, &l, "discord", "ch2", &q(16), vec![]).await;
    let r = last_request(&h);
    assert!(has(&r, SUMMARY), "{}", all(&r));
    assert_runs(&r, &(3..=16).collect::<Vec<_>>(), 16);
}

#[tokio::test]
async fn only_the_registered_kind_is_windowed() {
    // Same loop, a line and a discord conversation side by side.
    let h = Harness::new().await;
    let l0 = plain_loop(&h);
    seed(&h, &l0, "line", "gx", 1, 12).await;
    seed(&h, &l0, "discord", "cx", 1, 12).await;
    let l = windowed(&h, "line", 10);
    h.provider.push_response(text_response(&a(13)));
    drive(&h, &l, "line", "gx", &q(13), vec![]).await;
    let line_req = last_request(&h);
    h.provider.push_response(text_response(&a(13)));
    drive(&h, &l, "discord", "cx", &q(13), vec![]).await;
    let disc_req = last_request(&h);
    assert!(!has(&line_req, &q(3)) && has(&line_req, &q(4)));
    assert!(has(&disc_req, &q(1)));
}
