//! Blind acceptance tests for discord-markdown-tables, agent-runtime spec
//! "Channel 格式提示" (design D2/D3).

mod common;

use agents_agent_loop::prompt::{system_blocks_for, system_blocks_with};
use agents_agent_loop::testing::text_response;
use agents_agent_loop::{ChannelHints, ConversationTarget, PlatformFeatures};
use agents_core::testing::agent_spec;
#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use common::*;
use serde_json::Value;

const HINT: &str = "Replies are shown in TestChat. Do not use tables; use bullet lists.";
const OTHER: &str = "Other channel hint text.";

fn joined(blocks: &[Value]) -> String {
    blocks
        .iter()
        .map(|b| b["text"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>()
        .join("\n")
}

fn agent() -> agents_core::AgentSpec {
    let mut a = agent_spec("alpha");
    a.instructions = "You are Alpha.".into();
    a
}

#[test]
fn hint_adds_output_format_section_before_tool_use() {
    let a = agent();
    let t = joined(&system_blocks_for(
        &a,
        &PlatformFeatures::default(),
        Some(HINT),
        &[],
        false,
        false,
    ));
    let sect = t.find("# Output format").expect("section present");
    assert!(t.contains(HINT));
    let hint_at = t.find(HINT).unwrap();
    let tool = t.find("# Tool use").unwrap();
    assert!(sect < hint_at && hint_at < tool, "order wrong:\n{t}");
    assert!(t.find("# Environment").unwrap() < sect);
    assert_eq!(t.matches("# Output format").count(), 1);
}

#[test]
fn output_format_comes_after_platform_features() {
    let a = agent();
    let f = PlatformFeatures {
        gdrive: true,
        gcal: true,
        github: false,
    };
    let t = joined(&system_blocks_for(&a, &f, Some(HINT), &[], false, false));
    let feat = t.find("# Platform features").unwrap();
    let out = t.find("# Output format").unwrap();
    let tool = t.find("# Tool use").unwrap();
    assert!(feat < out && out < tool, "{t}");
}

#[test]
fn no_hint_means_no_section_and_identical_to_system_blocks_with() {
    let a = agent();
    for f in [
        PlatformFeatures::default(),
        PlatformFeatures {
            gdrive: true,
            gcal: false,
            github: false,
        },
        PlatformFeatures {
            gdrive: true,
            gcal: true,
            github: false,
        },
    ] {
        let for_none = system_blocks_for(&a, &f, None, &[], false, false);
        let with = system_blocks_with(&a, &f);
        assert_eq!(
            serde_json::to_string(&for_none).unwrap(),
            serde_json::to_string(&with).unwrap()
        );
        assert!(!joined(&for_none).contains("# Output format"));
    }
}

#[test]
fn hint_does_not_disturb_the_rest_of_the_prompt() {
    let a = agent();
    let f = PlatformFeatures::default();
    let with_hint = system_blocks_for(&a, &f, Some(HINT), &[], false, false);
    let without = system_blocks_with(&a, &f);
    assert_eq!(with_hint.len(), without.len());
    // Agent instructions block (with cache_control) is untouched.
    assert_eq!(with_hint.last(), without.last());
    assert_eq!(
        with_hint.last().unwrap()["cache_control"]["type"],
        "ephemeral"
    );
    // The base prompt differs only by the inserted section.
    let base_with = with_hint[0]["text"].as_str().unwrap();
    let base_without = without[0]["text"].as_str().unwrap();
    assert!(base_with.len() > base_without.len());
    let (head, tail) = base_without.split_once("# Tool use").unwrap();
    assert!(base_with.starts_with(head.trim_end()));
    assert!(base_with.ends_with(tail));
}

#[test]
fn same_agent_and_hint_twice_is_byte_identical() {
    let a = agent();
    let f = PlatformFeatures::default();
    let one =
        serde_json::to_string(&system_blocks_for(&a, &f, Some(HINT), &[], false, false)).unwrap();
    let two =
        serde_json::to_string(&system_blocks_for(&a, &f, Some(HINT), &[], false, false)).unwrap();
    assert_eq!(one, two);
}

#[test]
fn different_hints_give_different_prompts() {
    let a = agent();
    let f = PlatformFeatures::default();
    assert_ne!(
        system_blocks_for(&a, &f, Some(HINT), &[], false, false),
        system_blocks_for(&a, &f, Some(OTHER), &[], false, false)
    );
}

#[test]
fn channel_hints_registry_lookup() {
    let h = ChannelHints::new()
        .with("testchat", HINT)
        .with("other", OTHER);
    assert_eq!(h.get("testchat"), Some(HINT));
    assert_eq!(h.get("other"), Some(OTHER));
    assert_eq!(h.get("nope"), None);
    assert_eq!(ChannelHints::new().get("testchat"), None);
}

fn target(kind: &str, new: bool) -> ConversationTarget {
    let (channel_kind, conversation_key) = (kind.to_owned(), "k1".to_owned());
    if new {
        ConversationTarget::New {
            channel_kind,
            conversation_key,
        }
    } else {
        ConversationTarget::Continue {
            channel_kind,
            conversation_key,
        }
    }
}

/// Runs one turn on `kind` and returns the system prompt text the model saw.
async fn system_seen(kind: &str, new: bool, hints: Option<ChannelHints>) -> String {
    let h = Harness::new().await;
    h.provider.push_response(text_response("ok"));
    let mut l = h.agent_loop();
    if let Some(hints) = hints {
        l = l.with_channel_hints(hints);
    }
    let input = h.input_with(
        agents_core::RunId::new(),
        target(kind, new),
        "hi",
        Vec::new(),
    );
    l.run(input).await;
    let reqs = h.provider.requests();
    assert_eq!(reqs.len(), 1);
    joined(&reqs[0].system)
}

fn hints() -> ChannelHints {
    ChannelHints::new().with("testchat", HINT)
}

async fn baseline() -> String {
    let h = Harness::new().await;
    joined(&system_blocks_with(&h.agent, &PlatformFeatures::default()))
}

#[tokio::test]
async fn registered_kind_gets_hint_for_continue_target() {
    let t = system_seen("testchat", false, Some(hints())).await;
    assert!(t.contains("# Output format"), "{t}");
    assert!(t.contains(HINT));
    assert!(t.find("# Output format").unwrap() < t.find("# Tool use").unwrap());
}

#[tokio::test]
async fn registered_kind_gets_hint_for_new_target_scheduled() {
    let t = system_seen("testchat", true, Some(hints())).await;
    assert!(t.contains("# Output format"), "{t}");
    assert!(t.contains(HINT));
}

#[tokio::test]
async fn unregistered_kind_gets_no_section() {
    for new in [false, true] {
        let t = system_seen("elsewhere", new, Some(hints())).await;
        assert!(!t.contains("# Output format"), "{t}");
        assert!(!t.contains(HINT));
        assert_eq!(t, baseline().await);
    }
}

#[tokio::test]
async fn no_hints_configured_matches_previous_prompt() {
    let t = system_seen("testchat", false, None).await;
    assert!(!t.contains("# Output format"));
    assert_eq!(t, baseline().await);
}

#[tokio::test]
async fn two_runs_same_kind_have_identical_system() {
    let a = system_seen("testchat", false, Some(hints())).await;
    let b = system_seen("testchat", false, Some(hints())).await;
    assert_eq!(a, b);
}

#[tokio::test]
async fn hint_is_chosen_per_channel_kind() {
    let both = ChannelHints::new()
        .with("testchat", HINT)
        .with("other", OTHER);
    let t = system_seen("other", false, Some(both)).await;
    assert!(t.contains(OTHER));
    assert!(!t.contains(HINT));
}
