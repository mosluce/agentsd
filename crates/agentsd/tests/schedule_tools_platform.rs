//! agent-schedules 2.1 / 2.2 on the assembled platform: a channel message
//! gets the schedule tools acting for its author; a schedule firing does
//! not.

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;

use agents_agent_loop::testing::{text_response, tool_use_response};
use agents_core::testing::TEST_TENANT_ID;
use agentsd::schedule_tools::SCHEDULE_TOOL_NAMES;
use common::*;
use serde_json::json;

fn has_schedule_tool(names: &[String]) -> bool {
    names
        .iter()
        .any(|n| SCHEDULE_TOOL_NAMES.contains(&n.as_str()))
}

#[tokio::test]
async fn chat_message_proposes_for_its_author_and_scheduled_runs_have_no_schedule_tools() {
    let p = Platform::new().await;
    p.bind("chan-a", "agent-a").await;
    p.provider.push_response(tool_use_response(&[(
        "call-1",
        "schedule_propose",
        json!({"kind": "create", "cron": "0 9 * * *", "timezone": "Asia/Taipei",
               "prompt": "summarize the news", "delivery": "direct_message"}),
    )]));
    p.provider
        .push_response(text_response("Waiting for an admin."));
    let reply = p.say("chan-a", "t1", "every day at 9 DM me the news").await;
    assert_eq!(reply, "Waiting for an admin.");

    let reqs = p.requests();
    let chat_tools = tool_names(&reqs[0]);
    for name in SCHEDULE_TOOL_NAMES {
        assert!(chat_tools.iter().any(|n| n == name), "{chat_tools:?}");
    }
    let result = last_tool_result_text(&reqs[1]);
    assert!(result.contains("approv"), "{result}");

    let pending = p
        .assembly
        .scheduler
        .service(TEST_TENANT_ID)
        .pending_proposals(Some(&id("agent-a")))
        .await
        .unwrap();
    assert_eq!(pending.len(), 1);
    let proposal = &pending[0];
    // `message()` is sent by user `u1` in thread `t1` of `chan-a`.
    assert_eq!(proposal.requested_by, "u1");
    assert_eq!(proposal.origin.channel_id.as_deref(), Some("chan-a"));
    assert_eq!(proposal.origin.thread_id.as_deref(), Some("t1"));
    let draft = proposal.payload.draft.as_ref().unwrap();
    assert_eq!(
        draft.channel_key, "u1",
        "a direct message goes to the author"
    );
    assert!(result.contains(&proposal.id.to_string()), "{result}");

    // A schedule firing: no schedule tools.
    let schedule = p.add_schedule("agent-a", "chan-a", "daily").await;
    p.provider.push_response(text_response("the summary"));
    p.run_schedule_now("agent-a", schedule).await;
    let scheduled = tool_names(p.requests().last().unwrap());
    assert!(scheduled.iter().any(|n| n == "bash"), "{scheduled:?}");
    assert!(!has_schedule_tool(&scheduled), "{scheduled:?}");
}

#[tokio::test]
async fn turning_the_setting_off_hides_the_tools_from_chat_runs() {
    let p = Platform::new().await;
    p.bind("chan-a", "agent-a").await;
    let key = p.agent("agent-a").key;
    p.store
        .tenant(TEST_TENANT_ID)
        .set_schedule_tools_enabled(key, false)
        .await
        .unwrap();
    p.provider.push_response(text_response("ok"));
    p.say("chan-a", "t1", "hi").await;
    let tools = tool_names(&p.requests()[0]);
    assert!(!has_schedule_tool(&tools), "{tools:?}");
}
