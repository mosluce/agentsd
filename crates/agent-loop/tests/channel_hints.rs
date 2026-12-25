//! discord-markdown-tables task 2.2: the loop puts the registered channel
//! hint of the run's conversation kind into the system prompt.

mod common;

use agents_agent_loop::testing::text_response;
use agents_agent_loop::{ChannelHints, ConversationTarget};
use agents_core::RunId;
#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use common::*;

const HINT: &str = "- HINT_FOR_TESTS";

fn system_of(req: &agents_model::MessagesRequest) -> String {
    serde_json::to_string(&req.system).unwrap()
}

async fn run_on(h: &Harness, target: ConversationTarget) -> String {
    h.provider.push_response(text_response("ok"));
    let input = h.input_with(RunId::new(), target, "hi", vec![]);
    h.agent_loop()
        .with_channel_hints(ChannelHints::new().with("discord", HINT))
        .run(input)
        .await;
    system_of(h.provider.requests().last().unwrap())
}

fn target(new: bool, kind: &str, key: &str) -> ConversationTarget {
    let (channel_kind, conversation_key) = (kind.to_owned(), key.to_owned());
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

#[tokio::test]
async fn registered_kind_gets_the_hint_for_continue_and_new() {
    let h = Harness::new().await;
    for new in [false, true] {
        let s = run_on(&h, target(new, "discord", "k")).await;
        assert!(s.contains("# Output format"), "new={new}: {s}");
        assert!(s.contains("HINT_FOR_TESTS"), "new={new}: {s}");
    }
}

#[tokio::test]
async fn unregistered_kind_gets_no_output_format_section() {
    let h = Harness::new().await;
    for new in [false, true] {
        let s = run_on(&h, target(new, "slack", "k")).await;
        assert!(!s.contains("# Output format"), "new={new}: {s}");
    }
}

#[tokio::test]
async fn consecutive_runs_on_the_same_kind_have_identical_system_bytes() {
    let h = Harness::new().await;
    let a = run_on(&h, target(false, "discord", "k")).await;
    let b = run_on(&h, target(false, "discord", "k")).await;
    assert_eq!(a, b);
}
