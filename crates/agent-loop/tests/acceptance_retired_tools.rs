//! Blind acceptance tests for line-group-skill-edit-mode in the loop:
//! agent-runtime「呼叫已退役的技能提案工具」「已退役工具且沒有替代工具」and
//! agent-skills「沒有技能但可以修改」「沒有技能也不能修改」.

mod common;

use agents_agent_loop::PlatformFeatures;
use agents_agent_loop::prompt::{SkillSummary, system_blocks_for, system_blocks_with};
use agents_agent_loop::testing::{text_response, tool_use_response};
use agents_core::tool::ToolOutput;
#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use common::*;
use serde_json::{Value, json};

fn joined(blocks: &[Value]) -> String {
    blocks
        .iter()
        .map(|b| b["text"].as_str().unwrap_or_default().to_owned())
        .collect::<Vec<_>>()
        .join("\n")
}

fn result_text(block: &Value) -> String {
    match &block["content"] {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Runs one turn where the model calls `skill_propose`, with `tools`.
async fn call_retired(
    h: &Harness,
    key: &str,
    tools: Vec<std::sync::Arc<dyn agents_core::tool::Tool>>,
) -> (Value, CallLog) {
    let log: CallLog = Default::default();
    let _ = &log;
    h.provider.push_response(tool_use_response(&[(
        "tu_1",
        "skill_propose",
        json!({"name": "x", "description": "d", "body": "b"}),
    )]));
    h.provider.push_response(text_response("ok"));
    h.run(key, "remember", tools).await;
    let reqs = h.provider.requests();
    let results = last_tool_results(reqs.last().unwrap());
    assert_eq!(results.len(), 1);
    (results[0].clone(), log)
}

#[tokio::test]
async fn retired_propose_points_to_skill_write_when_offered() {
    let h = Harness::new().await;
    let log: CallLog = Default::default();
    let write = RecordingTool::new("skill_write", &log, |_| ToolOutput::ok("wrote")).arc();
    let (r, _) = call_retired(&h, "t1", vec![write]).await;
    assert_eq!(r["is_error"], json!(true), "{r}");
    let t = result_text(&r);
    let l = t.to_lowercase();
    assert!(l.contains("retired"), "{t}");
    assert!(t.contains("skill_write"), "{t}");
    assert!(l.contains("immediately"), "{t}");
    assert!(log.lock().unwrap().is_empty(), "nothing executed");
}

#[tokio::test]
async fn retired_propose_without_skill_write_says_this_run_cannot_change_skills() {
    let h = Harness::new().await;
    let log: CallLog = Default::default();
    let other = RecordingTool::new("skill_read", &log, |_| ToolOutput::ok("r")).arc();
    let (r, _) = call_retired(&h, "t2", vec![other]).await;
    assert_eq!(r["is_error"], json!(true), "{r}");
    let t = result_text(&r);
    let l = t.to_lowercase();
    assert!(l.contains("retired"), "{t}");
    assert!(l.contains("cannot") || l.contains("can't"), "{t}");
    assert!(!l.contains("use skill_write"), "{t}");
    assert!(log.lock().unwrap().is_empty(), "nothing executed");
    // With no tools at all, too.
    let h = Harness::new().await;
    let (r, _) = call_retired(&h, "t3", vec![]).await;
    let t = result_text(&r).to_lowercase();
    assert!(
        t.contains("retired") && !t.contains("use skill_write"),
        "{t}"
    );
}

#[tokio::test]
async fn other_unknown_tools_keep_the_plain_not_found_error() {
    let h = Harness::new().await;
    h.provider
        .push_response(tool_use_response(&[("tu_1", "no_such_tool", json!({}))]));
    h.provider.push_response(text_response("ok"));
    h.run("t4", "go", vec![]).await;
    let reqs = h.provider.requests();
    let r = &last_tool_results(reqs.last().unwrap())[0];
    assert_eq!(r["is_error"], json!(true));
    let t = result_text(r).to_lowercase();
    assert!(t.contains("not found"), "{t}");
    assert!(!t.contains("retired"), "{t}");
}

#[tokio::test]
async fn loop_adds_a_short_skills_section_when_skill_write_is_offered_without_skills() {
    let h = Harness::new().await;
    let log: CallLog = Default::default();
    h.provider.push_response(text_response("ok"));
    h.run(
        "s1",
        "hi",
        vec![RecordingTool::new("skill_write", &log, |_| ToolOutput::ok("")).arc()],
    )
    .await;
    h.provider.push_response(text_response("ok"));
    h.run(
        "s2",
        "hi",
        vec![RecordingTool::new("skill_read", &log, |_| ToolOutput::ok("")).arc()],
    )
    .await;
    let reqs = h.provider.requests();
    let with = serde_json::to_string(&reqs[0].system).unwrap();
    let without = serde_json::to_string(&reqs[1].system).unwrap();
    assert!(with.contains("# Skills"), "{with}");
    assert!(!without.contains("# Skills"), "{without}");
}

#[test]
fn no_skills_but_edits_offered_has_a_section_without_entries() {
    let mut a = agents_core::testing::agent_spec("alpha");
    a.instructions = "You are Alpha.".into();
    let f = PlatformFeatures::default();
    let t = joined(&system_blocks_for(&a, &f, None, &[], true, false));
    assert!(t.contains("# Skills"), "{t}");
    let l = t.to_lowercase();
    assert!(l.contains("immediately"), "says changes apply at once: {t}");
    assert!(t.contains("skill_write"), "{t}");
    assert!(
        l.contains("explicit") || l.contains("asks") || l.contains("ask"),
        "only when asked: {t}"
    );
    // No index entries: the same section with one skill lists it.
    let one = joined(&system_blocks_for(
        &a,
        &f,
        None,
        &[SkillSummary::new("UNIQUE-SKILL-NAME", "UNIQUE-DESC")],
        true,
        false,
    ));
    assert!(one.contains("UNIQUE-SKILL-NAME") && one.contains("UNIQUE-DESC"));
    assert!(!t.contains("UNIQUE-SKILL-NAME"));
}

#[test]
fn no_skills_and_no_edits_has_no_section_and_matches_the_old_prompt() {
    let mut a = agents_core::testing::agent_spec("alpha");
    a.instructions = "You are Alpha.".into();
    let f = PlatformFeatures::default();
    let blocks = system_blocks_for(&a, &f, None, &[], false, false);
    assert!(!joined(&blocks).contains("# Skills"));
    assert_eq!(
        serde_json::to_string(&blocks).unwrap(),
        serde_json::to_string(&system_blocks_with(&a, &f)).unwrap()
    );
}

#[test]
fn skills_with_edits_still_index_names_and_descriptions_only() {
    let mut a = agents_core::testing::agent_spec("alpha");
    a.instructions = "You are Alpha.".into();
    let f = PlatformFeatures::default();
    let skills = [
        SkillSummary::new("b-skill", "When B"),
        SkillSummary::new("a-skill", "When A"),
    ];
    for edits in [true, false] {
        let t = joined(&system_blocks_for(&a, &f, None, &skills, edits, false));
        assert!(t.contains("# Skills"));
        // Ordering is the caller's (store's) job; only presence here.
        assert!(t.contains("a-skill") && t.contains("b-skill"), "{t}");
        assert!(t.contains("When A") && t.contains("When B"));
    }
}
