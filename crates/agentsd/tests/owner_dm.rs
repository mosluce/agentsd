//! owner-dm-agent 2.2-2.5: direct messages of a tenant's owners are run by
//! the tenant's default agent (re-checked owner, not set / disabled /
//! deleted agent), `/new` resets the conversation between runs, the
//! schedule tools never use the direct message as a delivery channel, and
//! direct-message runs are metered and limited like any other run.

mod common;

use std::sync::Arc;
use std::time::Duration;

use agents_agent_loop::testing::{text_response, tool_use_response};
use agents_core::channel::{
    Author, ConversationRef, InboundHandler, InboundMessage, InboundRoute, MessageRef,
    OutboundTarget, RunStatus,
};
use agents_core::testing::{FakeChannel, TEST_TENANT_ID};
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::{AgentKey, TenantRole};
use agentsd::messages;
use chrono::{Duration as ChronoDuration, Utc};
use common::*;
use serde_json::json;

const OWNER: &str = "owner-1";
const DM: &str = "dm-owner-1";

fn dm_conv(dm: &str) -> ConversationRef {
    ConversationRef {
        channel_kind: FakeChannel::KIND.into(),
        channel_key: dm.into(),
        conversation_key: dm.into(),
    }
}

fn dm_message(author: &str, dm: &str, text: &str) -> InboundMessage {
    let message_id = format!("m-{}", uuid::Uuid::new_v4().simple());
    InboundMessage {
        route: InboundRoute::OwnerDirect,
        conversation: dm_conv(dm),
        source: MessageRef {
            channel_kind: FakeChannel::KIND.into(),
            channel_key: dm.into(),
            message_id: message_id.clone(),
        },
        message_id,
        author: Author {
            id: author.into(),
            display_name: "Owner".into(),
        },
        text: text.into(),
        attachments: vec![],
    }
}

fn author(id: &str) -> Author {
    Author {
        id: id.into(),
        display_name: "x".into(),
    }
}

async fn member(p: &Platform, user: &str, role: TenantRole) {
    p.store
        .tenant(TEST_TENANT_ID)
        .add_member(user, role)
        .await
        .unwrap();
}

fn key(p: &Platform, agent: &str) -> AgentKey {
    p.agent(agent).key
}

async fn set_default_agent(p: &Platform, agent: Option<&str>) {
    let k = agent.map(|a| key(p, a));
    p.store
        .tenant(TEST_TENANT_ID)
        .set_default_agent(k)
        .await
        .unwrap();
}

/// A platform whose owner [`OWNER`] chose `agent-a` as the direct-message
/// agent.
async fn platform_with(o: Options) -> Platform {
    let p = Platform::with(o).await;
    member(&p, OWNER, TenantRole::Owner).await;
    set_default_agent(&p, Some("agent-a")).await;
    p
}

async fn dm(p: &Platform, user: &str, text: &str) {
    p.assembly
        .chat
        .handle_for(TEST_TENANT_ID, dm_message(user, DM, text))
        .await;
}

/// Sends a direct message of [`OWNER`] and returns the one reply.
async fn owner_says(p: &Platform, text: &str) -> String {
    let before = p.sent_texts().len();
    dm(p, OWNER, text).await;
    let sent = p.channel.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), before + 1, "exactly one reply: {sent:?}");
    let (target, msg) = sent.last().unwrap().clone();
    assert_eq!(
        target,
        OutboundTarget::Conversation(dm_conv(DM)),
        "replies go to the direct message"
    );
    msg.text
}

fn statuses(p: &Platform) -> Vec<RunStatus> {
    p.channel
        .statuses
        .lock()
        .unwrap()
        .iter()
        .map(|(_, s)| *s)
        .collect()
}

// ---- 2.2: which agent, for whom ----

#[tokio::test]
async fn owner_dm_runs_the_default_agent_and_continues_the_conversation() {
    let p = platform_with(Options::default()).await;
    p.provider.push_response(text_response("noted"));
    p.provider.push_response(text_response("Falcon"));
    assert_eq!(
        owner_says(&p, "remember: the code name is Falcon").await,
        "noted"
    );
    assert_eq!(owner_says(&p, "what is the code name?").await, "Falcon");

    let reqs = p.requests();
    assert_eq!(reqs.len(), 2);
    let system = serde_json::to_string(&reqs[0].system).unwrap();
    assert!(system.contains("You are agent-a."), "{system}");
    assert_eq!(reqs[1].messages.len(), 3, "history continued");
    assert!(messages_json(&reqs[1]).contains("Falcon"));
    assert_eq!(statuses(&p).last(), Some(&RunStatus::Done));
}

#[tokio::test]
async fn two_owners_have_separate_conversations() {
    let p = platform_with(Options::default()).await;
    member(&p, "owner-2", TenantRole::Owner).await;
    p.provider.push_response(text_response("ok"));
    p.provider.push_response(text_response("hi"));
    dm(&p, OWNER, "secret of owner one").await;
    p.assembly
        .chat
        .handle_for(TEST_TENANT_ID, dm_message("owner-2", "dm-owner-2", "hello"))
        .await;
    let reqs = p.requests();
    assert_eq!(reqs[1].messages.len(), 1);
    assert!(!messages_json(&reqs[1]).contains("secret of owner one"));
}

#[tokio::test]
async fn non_owners_get_no_run_no_reply_and_no_reaction() {
    let p = platform_with(Options::default()).await;
    member(&p, "admin-1", TenantRole::Admin).await;
    p.provider.push_response(text_response("must not be used"));
    for user in ["admin-1", "stranger"] {
        dm(&p, user, "hello").await;
    }
    assert_eq!(p.provider.request_count(), 0);
    assert!(p.sent_texts().is_empty(), "{:?}", p.sent_texts());
    assert!(statuses(&p).is_empty());
}

#[tokio::test]
async fn a_demoted_owner_is_ignored() {
    let p = platform_with(Options::default()).await;
    p.provider.push_response(text_response("hi"));
    assert_eq!(owner_says(&p, "hello").await, "hi");
    let t = p.store.tenant(TEST_TENANT_ID);
    // Ownership transferred: another owner first, then the demotion.
    t.add_member("owner-2", TenantRole::Owner).await.unwrap();
    assert!(t.set_member_role(OWNER, TenantRole::Admin).await.unwrap());
    dm(&p, OWNER, "still there?").await;
    assert_eq!(p.provider.request_count(), 1);
    assert_eq!(p.sent_texts().len(), 1);
}

#[tokio::test]
async fn no_default_agent_set_is_explained_without_a_run() {
    let p = platform_with(Options::default()).await;
    set_default_agent(&p, None).await;
    p.provider.push_response(text_response("must not be used"));
    assert_eq!(
        owner_says(&p, "hello").await,
        messages::DEFAULT_AGENT_NOT_SET
    );
    assert_eq!(p.provider.request_count(), 0);
    assert!(statuses(&p).is_empty(), "not accepted for a run");
}

#[tokio::test]
async fn disabled_default_agent_is_explained_without_a_run() {
    let sandbox = Arc::new(FakeToolSandbox::new());
    let p = platform_with(Options {
        agents: format!(
            "{}{}",
            agent_toml("agent-a", "disabled = true"),
            agent_toml("agent-b", "")
        ),
        sandbox: Some(sandbox.clone()),
        ..Options::default()
    })
    .await;
    p.provider.push_response(text_response("must not be used"));
    assert_eq!(
        owner_says(&p, "hello").await,
        messages::default_agent_disabled(&id("agent-a"))
    );
    assert_eq!(p.provider.request_count(), 0);
    assert!(sandbox.started().is_empty());
}

#[tokio::test]
async fn deleted_default_agent_counts_as_not_set() {
    let p = platform_with(Options::default()).await;
    assert!(
        p.assembly
            .directory
            .delete(TEST_TENANT_ID, key(&p, "agent-a"))
            .await
            .unwrap()
    );
    assert_eq!(
        owner_says(&p, "hello").await,
        messages::DEFAULT_AGENT_NOT_SET
    );
    assert_eq!(p.provider.request_count(), 0);
}

#[tokio::test]
async fn changed_default_agent_does_not_see_the_old_agents_history() {
    let p = platform_with(Options::default()).await;
    p.provider.push_response(text_response("A noted"));
    p.provider.push_response(text_response("B here"));
    owner_says(&p, "secret for A").await;
    set_default_agent(&p, Some("agent-b")).await;
    assert_eq!(owner_says(&p, "hello").await, "B here");
    let reqs = p.requests();
    assert_eq!(reqs[1].messages.len(), 1);
    let system = serde_json::to_string(&reqs[1].system).unwrap();
    assert!(system.contains("You are agent-b."), "{system}");
    assert!(!messages_json(&reqs[1]).contains("secret for A"));
}

#[tokio::test]
async fn bound_route_is_unchanged_for_owners() {
    // A guild message of an owner still goes by the channel binding.
    let p = platform_with(Options::default()).await;
    p.bind("chan", "agent-b").await;
    p.provider.push_response(text_response("from B"));
    assert_eq!(p.say("chan", "t1", "hi").await, "from B");
    let system = serde_json::to_string(&p.requests()[0].system).unwrap();
    assert!(system.contains("You are agent-b."), "{system}");
}

// ---- 2.3: /new ----

#[tokio::test]
async fn reset_starts_an_empty_conversation_and_keeps_the_old_one() {
    let p = platform_with(Options::default()).await;
    p.provider.push_response(text_response("noted"));
    p.provider.push_response(text_response("I do not know"));
    owner_says(&p, "the code name is Falcon").await;

    let handler = p.assembly.chat.for_tenant(TEST_TENANT_ID);
    handler
        .reset_direct_conversation(&author(OWNER), dm_conv(DM))
        .await
        .unwrap();

    assert_eq!(
        owner_says(&p, "what is the code name?").await,
        "I do not know"
    );
    let reqs = p.requests();
    assert_eq!(reqs[1].messages.len(), 1, "empty history after /new");
    assert!(!messages_json(&reqs[1]).contains("Falcon"));
}

#[tokio::test]
async fn reset_without_a_default_agent_still_supersedes() {
    let p = platform_with(Options::default()).await;
    p.provider.push_response(text_response("noted"));
    p.provider.push_response(text_response("fresh"));
    owner_says(&p, "the code name is Falcon").await;
    set_default_agent(&p, None).await;
    p.assembly
        .chat
        .for_tenant(TEST_TENANT_ID)
        .reset_direct_conversation(&author(OWNER), dm_conv(DM))
        .await
        .unwrap();
    set_default_agent(&p, Some("agent-a")).await;
    owner_says(&p, "what is the code name?").await;
    assert_eq!(p.requests()[1].messages.len(), 1);
}

#[tokio::test]
async fn reset_by_a_non_owner_is_refused_and_changes_nothing() {
    let p = platform_with(Options::default()).await;
    member(&p, "admin-1", TenantRole::Admin).await;
    p.provider.push_response(text_response("noted"));
    p.provider.push_response(text_response("Falcon"));
    owner_says(&p, "the code name is Falcon").await;
    let handler = p.assembly.chat.for_tenant(TEST_TENANT_ID);
    for user in ["admin-1", "stranger"] {
        assert!(
            handler
                .reset_direct_conversation(&author(user), dm_conv(DM))
                .await
                .is_err(),
            "{user}"
        );
    }
    owner_says(&p, "what is the code name?").await;
    assert_eq!(p.requests()[1].messages.len(), 3, "history kept");
}

#[tokio::test]
async fn reset_waits_for_the_run_in_progress_which_completes_in_the_old_conversation() {
    let mut sandbox = FakeToolSandbox::new();
    sandbox.exec_delay = Some(Duration::from_millis(600));
    sandbox.push_output(0, "slow output\n");
    let p = Arc::new(
        platform_with(Options {
            sandbox: Some(Arc::new(sandbox)),
            ..Options::default()
        })
        .await,
    );
    p.provider.push_response(tool_use_response(&[(
        "c1",
        "bash",
        json!({"command": "sleep 1"}),
    )]));
    p.provider.push_response(text_response("slow answer"));
    p.provider.push_response(text_response("new conversation"));

    let run = {
        let p = p.clone();
        tokio::spawn(async move { dm(&p, OWNER, "the code name is Falcon; run a slow job").await })
    };
    // The run is in its tool call.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(p.provider.request_count(), 1);
    p.assembly
        .chat
        .for_tenant(TEST_TENANT_ID)
        .reset_direct_conversation(&author(OWNER), dm_conv(DM))
        .await
        .unwrap();
    // By the time /new returns, the run has finished and replied.
    assert_eq!(p.sent_texts(), ["slow answer"]);
    assert_eq!(p.provider.request_count(), 2);
    // The run continued its own (old) conversation.
    assert_eq!(p.requests()[1].messages.len(), 3);
    run.await.unwrap();

    owner_says(&p, "what is the code name?").await;
    let reqs = p.requests();
    assert_eq!(reqs[2].messages.len(), 1, "after /new: empty history");
    assert!(!messages_json(&reqs[2]).contains("Falcon"));
}

// ---- 2.4: schedule tools in a direct message ----

/// Has the default agent call `schedule_propose` with `input` and
/// returns the tool result the model saw.
async fn propose_in_dm(p: &Platform, input: serde_json::Value) -> String {
    let before = p.provider.request_count();
    p.provider
        .push_response(tool_use_response(&[("p1", "schedule_propose", input)]));
    p.provider.push_response(text_response("done"));
    dm(p, OWNER, "schedule something").await;
    let reqs = p.requests();
    assert_eq!(reqs.len(), before + 2);
    last_tool_result_text(&reqs[before + 1])
}

async fn pending(p: &Platform) -> Vec<agents_store::ScheduleProposal> {
    p.assembly
        .scheduler
        .service(TEST_TENANT_ID)
        .pending_proposals(Some(&id("agent-a")))
        .await
        .unwrap()
}

fn daily(extra: serde_json::Value) -> serde_json::Value {
    let mut v = json!({"kind": "create", "cron": "0 9 * * *", "prompt": "news digest"});
    v.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    v
}

#[tokio::test]
async fn channel_delivery_in_a_dm_needs_an_explicit_bound_channel() {
    let p = platform_with(Options::default()).await;
    p.bind("chan-a", "agent-a").await;
    p.bind("chan-b", "agent-b").await;

    let out = propose_in_dm(&p, daily(json!({"delivery": "channel"}))).await;
    assert!(out.contains("channel_id"), "{out}");
    let out = propose_in_dm(&p, daily(json!({"delivery": "channel", "channel_id": DM}))).await;
    assert!(out.contains("channel_id"), "{out}");
    let out = propose_in_dm(&p, daily(json!({"channel_id": "chan-b"}))).await;
    assert!(out.contains("bound"), "another agent's channel: {out}");
    assert!(pending(&p).await.is_empty(), "no proposal created");

    let out = propose_in_dm(
        &p,
        daily(json!({"delivery": "channel", "channel_id": "chan-a"})),
    )
    .await;
    assert!(out.contains("Proposal"), "{out}");
    let props = pending(&p).await;
    assert_eq!(props.len(), 1);
    let draft = props[0].payload.draft.as_ref().unwrap();
    assert_eq!(draft.channel_key, "chan-a");
}

#[tokio::test]
async fn dm_proposals_deliver_to_the_owner_and_report_back_in_the_dm() {
    let p = platform_with(Options::default()).await;
    // Without a destination, and with direct_message: both go to the owner.
    for input in [
        daily(json!({})),
        daily(json!({"delivery": "direct_message"})),
    ] {
        let out = propose_in_dm(&p, input).await;
        assert!(out.contains("Proposal"), "{out}");
    }
    let props = pending(&p).await;
    assert_eq!(props.len(), 2);
    for prop in &props {
        let draft = prop.payload.draft.as_ref().unwrap();
        let delivery = agents_scheduler::ScheduleDelivery::from_stored(
            &draft.channel_kind,
            &draft.channel_key,
        );
        assert!(
            matches!(&delivery, agents_scheduler::ScheduleDelivery::DirectMessage { user_id, .. } if user_id == OWNER),
            "{delivery:?}"
        );
        assert_ne!(
            draft.channel_key, DM,
            "the DM channel is never a destination"
        );
        assert_eq!(prop.requested_by, OWNER);
        assert_eq!(prop.origin.guild_id, None);
        assert_eq!(prop.origin.channel_id.as_deref(), Some(DM));
        assert_eq!(prop.origin.thread_id.as_deref(), Some(DM));
    }
}

// ---- 2.5: metering and quota ----

#[tokio::test]
async fn dm_runs_are_metered_for_the_tenant_and_the_default_agent() {
    let p = platform_with(Options::default()).await;
    p.provider.push_response(text_response("hi"));
    owner_says(&p, "hello").await;
    let now = Utc::now();
    let t = p.store.tenant(TEST_TENANT_ID);
    let a = t
        .usage_summary(
            Some(key(&p, "agent-a")),
            now - ChronoDuration::hours(1),
            now,
        )
        .await
        .unwrap();
    assert_eq!(a.calls, 1);
    assert_eq!(a.cost_micros, 600);
    let b = t
        .usage_summary(
            Some(key(&p, "agent-b")),
            now - ChronoDuration::hours(1),
            now,
        )
        .await
        .unwrap();
    assert_eq!(b.calls, 0);
    let month = t.month_usage(now).await.unwrap();
    assert_eq!(month.cost_micros, 600);
}

#[tokio::test]
async fn exhausted_quota_stops_dm_runs_before_they_start() {
    let p = platform_with(Options::default()).await;
    // A quota below one run's cost: the first run uses it up.
    p.store
        .operator()
        .set_monthly_quota(TEST_TENANT_ID, Some(100))
        .await
        .unwrap();
    p.assembly
        .runner
        .quota()
        .refresh_limits(TEST_TENANT_ID)
        .await
        .unwrap();
    p.provider.push_response(text_response("first"));
    p.provider.push_response(text_response("must not be used"));
    owner_says(&p, "hello").await;
    assert!(p.assembly.runner.quota().exhausted(TEST_TENANT_ID).await);

    assert_eq!(
        owner_says(&p, "again").await,
        messages::TENANT_QUOTA_EXHAUSTED
    );
    assert_eq!(p.provider.request_count(), 1, "no model call");
    assert_eq!(statuses(&p).last(), Some(&RunStatus::Failed));
}
