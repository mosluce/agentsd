//! Blind acceptance tests of owner-dm-agent tasks 2.2-2.5 (agentsd), written
//! against the spec scenarios of `discord-direct-messages` and
//! `scheduled-tasks`: an owner's direct messages go to the tenant's
//! default agent, the conversation continues until `/new`, runs in a
//! direct message are like runs in a thread (schedule tools, quota), and a
//! direct message from anyone but an owner never runs an agent.

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration as StdDuration;

use agents_agent_loop::testing::{text_response, tool_use_response};
use agents_channel_discord::{ChannelPlacement, DiscordApi, ProposalCard};
use agents_core::channel::{
    Author, ChannelError, ConversationRef, InboundHandler, InboundMessage, InboundRoute,
    MessageRef, OutboundTarget, RunStatus, SharedChannels,
};
use agents_core::testing::{FakeChannel, TEST_TENANT_ID, agent_spec};
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::{AgentKey, AgentSpec, TenantId, TenantRole};
use agents_model::MessagesRequest;
use agents_scheduler::{
    Actor, DecisionSource, ManualClock, ScheduleChange, ScheduleDelivery, ScheduleDraftInput,
    ScheduledRun, ScheduledRunner, Scheduler, SchedulerDeps, SchedulerSettings,
};
use agents_store::{ProposalOrigin, ProposalStatus, Schedule, Store};
use agents_tenancy::{AgentDirectory, DirectoryConfig};
use agentsd::messages;
use agentsd::proposals::{ProposalCards, TenantApis};
use async_trait::async_trait;
use chrono::{Duration, TimeZone, Utc};
use common::*;
use serde_json::{Value, json};

const OWNER: &str = "acc-owner";
const OWNER_DM: &str = "acc-dm-owner";
const OWNER2: &str = "acc-owner-2";
const OWNER2_DM: &str = "acc-dm-owner-2";

// ------------------------------------------------------------------ helpers

fn dm_conv(dm: &str) -> ConversationRef {
    ConversationRef {
        channel_kind: FakeChannel::KIND.into(),
        channel_key: dm.into(),
        conversation_key: dm.into(),
    }
}

fn who(id: &str) -> Author {
    Author {
        id: id.into(),
        display_name: format!("user {id}"),
    }
}

fn dm_msg(author: &str, dm: &str, text: &str) -> InboundMessage {
    let message_id = format!("acc-{}", uuid::Uuid::new_v4().simple());
    InboundMessage {
        route: InboundRoute::OwnerDirect,
        conversation: dm_conv(dm),
        source: MessageRef {
            channel_kind: FakeChannel::KIND.into(),
            channel_key: dm.into(),
            message_id: message_id.clone(),
        },
        message_id,
        author: who(author),
        text: text.into(),
        attachments: vec![],
    }
}

fn akey(p: &Platform, slug: &str) -> AgentKey {
    p.agent(slug).key
}

async fn choose(p: &Platform, slug: Option<&str>) {
    let k = slug.map(|s| akey(p, s));
    p.store
        .tenant(TEST_TENANT_ID)
        .set_default_agent(k)
        .await
        .unwrap();
}

async fn add(p: &Platform, user: &str, role: TenantRole) {
    p.store
        .tenant(TEST_TENANT_ID)
        .add_member(user, role)
        .await
        .unwrap();
}

/// Platform with owner [`OWNER`] and `agent-a` as default agent.
async fn setup(o: Options) -> Platform {
    let p = Platform::with(o).await;
    add(&p, OWNER, TenantRole::Owner).await;
    choose(&p, Some("agent-a")).await;
    p
}

async fn send(p: &Platform, author: &str, dm: &str, text: &str) {
    p.assembly
        .chat
        .handle_for(TEST_TENANT_ID, dm_msg(author, dm, text))
        .await;
}

/// Sends a direct message and returns the single reply, checking it was
/// sent straight into the direct message (no thread).
async fn ask(p: &Platform, author: &str, dm: &str, text: &str) -> String {
    let before = p.channel.sent.lock().unwrap().len();
    send(p, author, dm, text).await;
    let sent = p.channel.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), before + 1, "one reply expected: {sent:?}");
    let (target, msg) = sent.last().unwrap().clone();
    assert_eq!(target, OutboundTarget::Conversation(dm_conv(dm)));
    msg.text
}

fn status_list(p: &Platform) -> Vec<RunStatus> {
    p.channel
        .statuses
        .lock()
        .unwrap()
        .iter()
        .map(|(_, s)| *s)
        .collect()
}

fn system_of(req: &MessagesRequest) -> String {
    serde_json::to_string(&req.system).unwrap()
}

/// The `tool_result` blocks of the request's last message.
fn tool_results(req: &MessagesRequest) -> Vec<Value> {
    req.messages.last().unwrap()["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["type"] == "tool_result")
        .cloned()
        .collect()
}

fn assert_nothing_happened(p: &Platform) {
    assert_eq!(p.provider.request_count(), 0, "the model was called");
    assert!(
        p.channel.sent.lock().unwrap().is_empty(),
        "something was sent"
    );
    assert!(status_list(p).is_empty(), "a status was set");
}

// --------------------------------------------- defense in depth: owners only

#[tokio::test]
async fn acc_non_owner_direct_messages_never_run() {
    let p = setup(Options::default()).await;
    add(&p, "acc-admin", TenantRole::Admin).await;
    // Owner of another tenant, not a member of this one.
    p.store
        .operator()
        .create_tenant("Other", "acc-foreign-owner")
        .await
        .unwrap();
    p.provider.push_response(text_response("must not run"));
    for user in ["acc-admin", "acc-foreign-owner", "acc-stranger"] {
        send(&p, user, "acc-dm-x", "hello").await;
    }
    assert_nothing_happened(&p);
}

#[tokio::test]
async fn acc_non_owner_is_ignored_even_without_a_default_agent() {
    // The "not set" explanation is for owners only.
    let p = setup(Options::default()).await;
    choose(&p, None).await;
    add(&p, "acc-admin", TenantRole::Admin).await;
    send(&p, "acc-admin", "acc-dm-x", "hello").await;
    send(&p, "acc-stranger", "acc-dm-y", "hello").await;
    assert_nothing_happened(&p);
}

#[tokio::test]
async fn acc_owner_demoted_to_admin_is_ignored_and_history_kept() {
    let p = setup(Options::default()).await;
    p.provider.push_response(text_response("hello owner"));
    assert_eq!(ask(&p, OWNER, OWNER_DM, "hi").await, "hello owner");
    let t = p.store.tenant(TEST_TENANT_ID);
    t.add_member(OWNER2, TenantRole::Owner).await.unwrap();
    t.set_member_role(OWNER, TenantRole::Admin).await.unwrap();
    send(&p, OWNER, OWNER_DM, "again").await;
    assert_eq!(p.provider.request_count(), 1);
    assert_eq!(p.sent_texts().len(), 1);
    // The earlier conversation is still there.
    let a = t.agent(akey(&p, "agent-a")).await.unwrap();
    let conv = a
        .active_conversation(FakeChannel::KIND, OWNER_DM)
        .await
        .unwrap()
        .expect("conversation kept");
    assert!(!a.conversation_messages(conv.id).await.unwrap().is_empty());
}

// ----------------------------------------- the tenant's default agent

#[tokio::test]
async fn acc_owner_message_is_answered_by_the_default_agent_in_the_dm() {
    let p = setup(Options::default()).await;
    p.bind("acc-chan", "agent-b").await;
    p.provider.push_response(text_response("answer from A"));
    assert_eq!(ask(&p, OWNER, OWNER_DM, "hello").await, "answer from A");
    let reqs = p.requests();
    assert_eq!(reqs.len(), 1);
    assert!(system_of(&reqs[0]).contains("You are agent-a."));
    assert!(!system_of(&reqs[0]).contains("You are agent-b."));
    let st = status_list(&p);
    assert!(!st.is_empty(), "status reactions as in a thread");
    assert_eq!(st.last(), Some(&RunStatus::Done));
}

#[tokio::test]
async fn acc_unset_default_agent_is_explained_and_nothing_runs() {
    let p = setup(Options::default()).await;
    choose(&p, None).await;
    p.provider.push_response(text_response("must not run"));
    let reply = ask(&p, OWNER, OWNER_DM, "hello").await;
    assert_eq!(reply, messages::DEFAULT_AGENT_NOT_SET);
    assert!(reply.contains("console"), "points to the console: {reply}");
    assert_eq!(p.provider.request_count(), 0);
}

#[tokio::test]
async fn acc_disabled_default_agent_is_explained_and_nothing_runs() {
    let sandbox = Arc::new(FakeToolSandbox::new());
    let p = setup(Options {
        agents: format!(
            "{}{}",
            agent_toml("agent-a", "disabled = true"),
            agent_toml("agent-b", "")
        ),
        sandbox: Some(sandbox.clone()),
        ..Options::default()
    })
    .await;
    p.provider.push_response(text_response("must not run"));
    let reply = ask(&p, OWNER, OWNER_DM, "hello").await;
    assert_eq!(reply, messages::default_agent_disabled(&id("agent-a")));
    assert!(reply.contains("agent-a"), "{reply}");
    assert!(reply.to_lowercase().contains("disabled"), "{reply}");
    assert_eq!(p.provider.request_count(), 0);
    assert!(sandbox.started().is_empty());
}

#[tokio::test]
async fn acc_deleting_the_default_agent_unsets_it() {
    let p = setup(Options::default()).await;
    p.provider.push_response(text_response("before delete"));
    assert_eq!(ask(&p, OWNER, OWNER_DM, "hi").await, "before delete");
    assert!(
        p.assembly
            .directory
            .delete(TEST_TENANT_ID, akey(&p, "agent-a"))
            .await
            .unwrap()
    );
    assert_eq!(
        p.store
            .tenant(TEST_TENANT_ID)
            .default_agent()
            .await
            .unwrap(),
        None
    );
    p.provider.push_response(text_response("must not run"));
    assert_eq!(
        ask(&p, OWNER, OWNER_DM, "hi again").await,
        messages::DEFAULT_AGENT_NOT_SET
    );
    assert_eq!(p.provider.request_count(), 1);
}

#[tokio::test]
async fn acc_switched_default_agent_does_not_get_the_old_history() {
    let p = setup(Options::default()).await;
    p.provider.push_response(text_response("W noted"));
    p.provider.push_response(text_response("R here"));
    ask(&p, OWNER, OWNER_DM, "the password is Kestrel").await;
    // Changed without a restart.
    choose(&p, Some("agent-b")).await;
    assert_eq!(ask(&p, OWNER, OWNER_DM, "what is it?").await, "R here");
    let reqs = p.requests();
    assert!(system_of(&reqs[1]).contains("You are agent-b."));
    assert_eq!(reqs[1].messages.len(), 1, "fresh history for R");
    assert!(!messages_json(&reqs[1]).contains("Kestrel"));
}

// ------------------------------------------------- conversation continuation

#[tokio::test]
async fn acc_consecutive_dms_continue_the_conversation() {
    let p = setup(Options::default()).await;
    p.provider.push_response(text_response("ok"));
    p.provider.push_response(text_response("Falcon"));
    ask(&p, OWNER, OWNER_DM, "remember the code name is Falcon").await;
    assert_eq!(
        ask(&p, OWNER, OWNER_DM, "what is the code name?").await,
        "Falcon"
    );
    let reqs = p.requests();
    assert_eq!(reqs[1].messages.len(), 3);
    assert!(messages_json(&reqs[1]).contains("remember the code name is Falcon"));
    // No thread was created: every reply went to the DM conversation.
    for (target, _) in p.channel.sent.lock().unwrap().iter() {
        assert_eq!(target, &OutboundTarget::Conversation(dm_conv(OWNER_DM)));
    }
}

#[tokio::test]
async fn acc_two_owners_have_independent_conversations() {
    let p = setup(Options::default()).await;
    add(&p, OWNER2, TenantRole::Owner).await;
    p.provider.push_response(text_response("one"));
    p.provider.push_response(text_response("two"));
    p.provider.push_response(text_response("three"));
    p.provider.push_response(text_response("four"));
    ask(&p, OWNER, OWNER_DM, "owner one secret Alpha").await;
    ask(&p, OWNER2, OWNER2_DM, "owner two secret Bravo").await;
    ask(&p, OWNER, OWNER_DM, "next one").await;
    ask(&p, OWNER2, OWNER2_DM, "next two").await;
    let reqs = p.requests();
    assert_eq!(reqs[1].messages.len(), 1);
    assert!(!messages_json(&reqs[1]).contains("Alpha"));
    let r2 = messages_json(&reqs[2]);
    assert!(r2.contains("Alpha") && !r2.contains("Bravo"), "{r2}");
    let r3 = messages_json(&reqs[3]);
    assert!(r3.contains("Bravo") && !r3.contains("Alpha"), "{r3}");
}

// --------------------------------------------------------------------- /new

#[tokio::test]
async fn acc_new_starts_an_empty_conversation_and_keeps_old_history() {
    let p = setup(Options::default()).await;
    p.provider.push_response(text_response("noted"));
    p.provider.push_response(text_response("I don't know"));
    ask(&p, OWNER, OWNER_DM, "the code name is Falcon").await;
    let a = p
        .store
        .tenant(TEST_TENANT_ID)
        .agent(akey(&p, "agent-a"))
        .await
        .unwrap();
    let old = a
        .active_conversation(FakeChannel::KIND, OWNER_DM)
        .await
        .unwrap()
        .unwrap();
    let old_msgs = a.conversation_messages(old.id).await.unwrap();
    assert!(!old_msgs.is_empty());

    let handler = p.assembly.chat.for_tenant(TEST_TENANT_ID);
    handler
        .reset_direct_conversation(&who(OWNER), dm_conv(OWNER_DM))
        .await
        .expect("owner may reset");

    assert_eq!(
        ask(&p, OWNER, OWNER_DM, "what is the code name?").await,
        "I don't know"
    );
    let reqs = p.requests();
    assert_eq!(reqs[1].messages.len(), 1);
    assert!(!messages_json(&reqs[1]).contains("Falcon"));

    // The old history is neither deleted nor modified.
    assert_eq!(
        a.conversation_messages(old.id).await.unwrap().len(),
        old_msgs.len()
    );
    let new = a
        .active_conversation(FakeChannel::KIND, OWNER_DM)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(new.id, old.id);
}

#[tokio::test]
async fn acc_new_by_one_owner_does_not_reset_the_other_owner() {
    let p = setup(Options::default()).await;
    add(&p, OWNER2, TenantRole::Owner).await;
    p.provider.push_response(text_response("1"));
    p.provider.push_response(text_response("2"));
    p.provider.push_response(text_response("3"));
    ask(&p, OWNER, OWNER_DM, "first owner note").await;
    ask(&p, OWNER2, OWNER2_DM, "second owner note").await;
    p.assembly
        .chat
        .for_tenant(TEST_TENANT_ID)
        .reset_direct_conversation(&who(OWNER), dm_conv(OWNER_DM))
        .await
        .unwrap();
    ask(&p, OWNER2, OWNER2_DM, "still there?").await;
    assert_eq!(p.requests()[2].messages.len(), 3, "owner 2 continues");
}

#[tokio::test]
async fn acc_new_by_non_owner_is_refused_and_changes_nothing() {
    let p = setup(Options::default()).await;
    add(&p, "acc-admin", TenantRole::Admin).await;
    p.provider.push_response(text_response("noted"));
    p.provider.push_response(text_response("Falcon"));
    ask(&p, OWNER, OWNER_DM, "the code name is Falcon").await;
    let handler = p.assembly.chat.for_tenant(TEST_TENANT_ID);
    for user in ["acc-admin", "acc-stranger"] {
        assert!(
            handler
                .reset_direct_conversation(&who(user), dm_conv(OWNER_DM))
                .await
                .is_err(),
            "{user} must not reset"
        );
    }
    assert_eq!(ask(&p, OWNER, OWNER_DM, "code name?").await, "Falcon");
    assert_eq!(p.requests()[1].messages.len(), 3);
}

#[tokio::test]
async fn acc_new_during_a_run_lets_the_run_finish_and_later_dms_start_empty() {
    let mut sandbox = FakeToolSandbox::new();
    sandbox.exec_delay = Some(StdDuration::from_millis(500));
    sandbox.push_output(0, "done\n");
    let p = Arc::new(
        setup(Options {
            sandbox: Some(Arc::new(sandbox)),
            ..Options::default()
        })
        .await,
    );
    p.provider.push_response(tool_use_response(&[(
        "t1",
        "bash",
        json!({"command": "sleep 1"}),
    )]));
    p.provider.push_response(text_response("slow reply"));
    p.provider.push_response(text_response("fresh reply"));

    let run = {
        let p = p.clone();
        tokio::spawn(async move { send(&p, OWNER, OWNER_DM, "Falcon: start the slow job").await })
    };
    // Wait until the run is in its tool call.
    let deadline = tokio::time::Instant::now() + StdDuration::from_secs(5);
    while p.provider.request_count() < 1 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(StdDuration::from_millis(10)).await;
    }
    assert_eq!(p.provider.request_count(), 1);

    let reset = {
        let p = p.clone();
        tokio::spawn(async move {
            p.assembly
                .chat
                .for_tenant(TEST_TENANT_ID)
                .reset_direct_conversation(&who(OWNER), dm_conv(OWNER_DM))
                .await
        })
    };
    reset.await.unwrap().expect("reset succeeds");
    run.await.unwrap();

    // The run in progress completed normally and replied in the DM.
    assert_eq!(p.sent_texts(), ["slow reply"]);
    let reqs = p.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[1].messages.len(), 3, "run kept its own history");
    assert_eq!(status_list(&p).last(), Some(&RunStatus::Done));

    // After /new: a new conversation.
    assert_eq!(
        ask(&p, OWNER, OWNER_DM, "what was the code name?").await,
        "fresh reply"
    );
    let reqs = p.requests();
    assert_eq!(reqs[2].messages.len(), 1);
    assert!(!messages_json(&reqs[2]).contains("Falcon"));
}

// ----------------------------------------------- runs like a thread: tools

async fn propose(p: &Platform, input: Value) -> Value {
    let before = p.provider.request_count();
    p.provider
        .push_response(tool_use_response(&[("s1", "schedule_propose", input)]));
    p.provider.push_response(text_response("ok"));
    send(p, OWNER, OWNER_DM, "please schedule it").await;
    let reqs = p.requests();
    assert_eq!(reqs.len(), before + 2, "tool loop ran");
    let results = tool_results(&reqs[before + 1]);
    assert_eq!(results.len(), 1, "{results:?}");
    results[0].clone()
}

fn is_error(result: &Value) -> bool {
    result["is_error"].as_bool().unwrap_or(false)
}

fn result_text(result: &Value) -> String {
    match &result["content"] {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join(""),
        other => other.to_string(),
    }
}

async fn pending_for(p: &Platform, slug: &str) -> Vec<agents_store::ScheduleProposal> {
    p.assembly
        .scheduler
        .service(TEST_TENANT_ID)
        .pending_proposals(Some(&id(slug)))
        .await
        .unwrap()
}

fn digest(extra: Value) -> Value {
    let mut v = json!({
        "kind": "create",
        "cron": "0 9 * * *",
        "timezone": "Asia/Taipei",
        "prompt": "summarize the news and DM me"
    });
    v.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    v
}

#[tokio::test]
async fn acc_schedule_tools_are_offered_in_a_dm() {
    let p = setup(Options::default()).await;
    p.provider.push_response(text_response("hi"));
    ask(&p, OWNER, OWNER_DM, "hello").await;
    let names = tool_names(&p.requests()[0]);
    assert!(
        names.iter().any(|n| n == "schedule_propose"),
        "schedule tools as in a thread: {names:?}"
    );
}

#[tokio::test]
async fn acc_dm_proposal_requester_is_the_owner_and_delivery_is_dm_to_owner() {
    let p = setup(Options::default()).await;
    let r = propose(&p, digest(json!({"delivery": "direct_message"}))).await;
    assert!(!is_error(&r), "{r}");
    let props = pending_for(&p, "agent-a").await;
    assert_eq!(props.len(), 1);
    let prop = &props[0];
    assert_eq!(prop.requested_by, OWNER);
    let draft = prop.payload.draft.as_ref().unwrap();
    let delivery = ScheduleDelivery::from_stored(&draft.channel_kind, &draft.channel_key);
    match &delivery {
        ScheduleDelivery::DirectMessage { user_id, .. } => assert_eq!(user_id, OWNER),
        other => panic!("expected a DM to the owner, got {other:?}"),
    }
    // The proposal reports back to the DM conversation.
    assert_eq!(prop.origin.guild_id, None);
    assert_eq!(prop.origin.thread_id.as_deref(), Some(OWNER_DM));
}

#[tokio::test]
async fn acc_dm_channel_delivery_without_a_bound_channel_is_an_error() {
    let p = setup(Options::default()).await;
    p.bind("acc-chan-b", "agent-b").await;

    // Channel delivery without naming a channel.
    let r = propose(&p, digest(json!({"delivery": "channel"}))).await;
    assert!(is_error(&r), "{r}");
    let t = result_text(&r);
    assert!(
        t.contains("direct message") && t.contains("channel_id"),
        "{t}"
    );

    // The DM itself is not a delivery channel.
    let r = propose(
        &p,
        digest(json!({"delivery": "channel", "channel_id": OWNER_DM})),
    )
    .await;
    assert!(is_error(&r), "{r}");

    // A channel bound to another agent.
    let r = propose(
        &p,
        digest(json!({"delivery": "channel", "channel_id": "acc-chan-b"})),
    )
    .await;
    assert!(is_error(&r), "{r}");
    assert!(result_text(&r).contains("bound"), "{r}");

    // An unbound channel.
    let r = propose(
        &p,
        digest(json!({"delivery": "channel", "channel_id": "acc-nowhere"})),
    )
    .await;
    assert!(is_error(&r), "{r}");

    assert!(pending_for(&p, "agent-a").await.is_empty(), "no proposal");
    assert!(pending_for(&p, "agent-b").await.is_empty());
}

#[tokio::test]
async fn acc_dm_channel_delivery_to_own_bound_channel_works() {
    let p = setup(Options::default()).await;
    p.bind("acc-chan-a", "agent-a").await;
    let r = propose(
        &p,
        digest(json!({"delivery": "channel", "channel_id": "acc-chan-a"})),
    )
    .await;
    assert!(!is_error(&r), "{r}");
    let props = pending_for(&p, "agent-a").await;
    assert_eq!(props.len(), 1);
    assert_eq!(
        props[0].payload.draft.as_ref().unwrap().channel_key,
        "acc-chan-a"
    );
}

// ------------------------------------------- runs like a thread: metering

#[tokio::test]
async fn acc_dm_quota_exhausted_replies_failure_without_running() {
    let p = setup(Options::default()).await;
    p.store
        .operator()
        .set_monthly_quota(TEST_TENANT_ID, Some(0))
        .await
        .unwrap();
    p.assembly
        .runner
        .quota()
        .refresh_limits(TEST_TENANT_ID)
        .await
        .unwrap();
    p.provider.push_response(text_response("must not run"));
    assert_eq!(
        ask(&p, OWNER, OWNER_DM, "hello").await,
        messages::TENANT_QUOTA_EXHAUSTED
    );
    assert_eq!(p.provider.request_count(), 0);
    assert_eq!(status_list(&p).last(), Some(&RunStatus::Failed));
}

#[tokio::test]
async fn acc_dm_usage_belongs_to_tenant_and_default_agent() {
    let p = setup(Options::default()).await;
    p.provider.push_response(text_response("hi"));
    ask(&p, OWNER, OWNER_DM, "hello").await;
    let now = Utc::now();
    let t = p.store.tenant(TEST_TENANT_ID);
    let a = t
        .usage_summary(Some(akey(&p, "agent-a")), now - Duration::hours(1), now)
        .await
        .unwrap();
    assert_eq!(a.calls, 1);
    assert!(a.cost_micros > 0);
    let b = t
        .usage_summary(Some(akey(&p, "agent-b")), now - Duration::hours(1), now)
        .await
        .unwrap();
    assert_eq!(b.calls, 0);
    assert_eq!(t.month_usage(now).await.unwrap().cost_micros, a.cost_micros);
}

// ---------------------------------- proposal from a DM expires: reply in DM

struct NoRunner;

#[async_trait]
impl ScheduledRunner for NoRunner {
    async fn run(&self, _: &AgentSpec, _: &Schedule) -> ScheduledRun {
        ScheduledRun {
            succeeded: true,
            text: String::new(),
            detail: String::new(),
            conversation: None,
        }
    }
    async fn delivered(&self, _: &AgentSpec, _: &ScheduledRun, _: &ConversationRef) {}
}

#[derive(Default)]
struct RecordingDiscord {
    calls: Mutex<Vec<String>>,
    cards: Mutex<u32>,
}

#[async_trait]
impl DiscordApi for RecordingDiscord {
    async fn placement(&self, _: &str) -> Result<ChannelPlacement, ChannelError> {
        Ok(ChannelPlacement::Main)
    }
    async fn create_thread_from_message(
        &self,
        c: &str,
        _: &str,
        _: &str,
    ) -> Result<String, ChannelError> {
        self.calls.lock().unwrap().push(format!("thread {c}"));
        Ok("t".into())
    }
    async fn create_thread(&self, c: &str, _: &str) -> Result<String, ChannelError> {
        self.calls.lock().unwrap().push(format!("thread {c}"));
        Ok("t".into())
    }
    async fn send_message(&self, c: &str, text: &str) -> Result<(), ChannelError> {
        self.calls.lock().unwrap().push(format!("send {c} {text}"));
        Ok(())
    }
    async fn reply(&self, c: &str, m: &str, text: &str) -> Result<(), ChannelError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("reply {c} {m} {text}"));
        Ok(())
    }
    async fn broadcast_typing(&self, _: &str) -> Result<(), ChannelError> {
        Ok(())
    }
    async fn send_card(&self, c: &str, _: &ProposalCard) -> Result<String, ChannelError> {
        let mut n = self.cards.lock().unwrap();
        *n += 1;
        let id = format!("card-{n}");
        self.calls.lock().unwrap().push(format!("card {c} {id}"));
        Ok(id)
    }
    async fn edit_card(&self, c: &str, m: &str, _: &ProposalCard) -> Result<(), ChannelError> {
        self.calls.lock().unwrap().push(format!("edit {c} {m}"));
        Ok(())
    }
}

struct OneApi(HashMap<TenantId, Arc<RecordingDiscord>>);

impl TenantApis for OneApi {
    fn api(&self, tenant: TenantId) -> Option<Arc<dyn DiscordApi>> {
        self.0
            .get(&tenant)
            .map(|a| a.clone() as Arc<dyn DiscordApi>)
    }
}

#[tokio::test]
async fn acc_dm_proposal_expiry_is_reported_in_the_dm() {
    let spec = agent_spec("alpha");
    let store = Store::open_in_memory().await.unwrap();
    agents_store::testing::register_test_agents(&store, std::slice::from_ref(&spec))
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let directory = Arc::new(
        AgentDirectory::load(
            store.clone(),
            DirectoryConfig {
                data_dir: dir.path().to_path_buf(),
                default_resources: agents_core::config::LimitsConfig::default().resources,
            },
        )
        .await
        .unwrap(),
    );
    let clock = Arc::new(ManualClock::new(
        Utc.with_ymd_and_hms(2026, 3, 2, 3, 0, 0).unwrap(),
    ));
    let scheduler = Scheduler::new(SchedulerDeps {
        store,
        runner: Arc::new(NoRunner),
        channels: Arc::new(SharedChannels::new(vec![Arc::new(FakeChannel::default())])),
        agents: Arc::new(agents_scheduler::StaticAgents::new(vec![spec.clone()])),
        clock: clock.clone(),
        gate: Arc::new(agents_scheduler::AllowAll),
        settings: SchedulerSettings {
            tick_interval: StdDuration::from_secs(15),
            min_interval: StdDuration::from_secs(600),
            catch_up_window: StdDuration::from_secs(3600),
            run_timeout: StdDuration::from_secs(5),
        },
    });
    let discord = Arc::new(RecordingDiscord::default());
    let mut apis = HashMap::new();
    apis.insert(TEST_TENANT_ID, discord.clone());
    let cards = ProposalCards::new(scheduler.clone(), directory, Arc::new(OneApi(apis)));
    let mut events = scheduler.proposal_events();

    // Proposed in the owner's direct message: no guild, the DM channel is
    // both the channel and the conversation.
    let svc = scheduler.service(TEST_TENANT_ID);
    let prop = svc
        .propose(
            &spec.id,
            &Actor::Agent {
                run_id: "run-dm".into(),
                requester: OWNER.into(),
            },
            ScheduleChange::Create(ScheduleDraftInput {
                cron: "0 9 * * *".into(),
                timezone: "Asia/Taipei".into(),
                prompt: "news digest".into(),
                delivery: ScheduleDelivery::direct_message(FakeChannel::KIND, OWNER),
            }),
            ProposalOrigin {
                guild_id: None,
                channel_id: Some(OWNER_DM.into()),
                thread_id: Some(OWNER_DM.into()),
                channel_kind: None,
            },
        )
        .await
        .unwrap();
    cards.post(&prop).await.unwrap();

    clock.advance(Duration::hours(25));
    scheduler.tick().await.unwrap();
    let ev = tokio::time::timeout(StdDuration::from_secs(5), async {
        loop {
            let ev = events.recv().await.unwrap();
            if ev.source == DecisionSource::Expiry {
                return ev;
            }
        }
    })
    .await
    .expect("expiry event");
    assert_eq!(ev.proposal.id, prop.id);
    cards.on_event(&ev).await;

    assert_eq!(
        svc.proposal(prop.id).await.unwrap().status,
        ProposalStatus::Expired
    );
    let calls = discord.calls.lock().unwrap().clone();
    assert!(
        calls.iter().all(|c| !c.starts_with("thread ")),
        "no thread in a DM: {calls:?}"
    );
    assert_eq!(calls[0], format!("card {OWNER_DM} card-1"), "{calls:?}");
    let notice = calls
        .iter()
        .find(|c| c.contains("expired"))
        .unwrap_or_else(|| panic!("an expiry reply: {calls:?}"));
    assert!(
        notice.starts_with(&format!("reply {OWNER_DM} "))
            || notice.starts_with(&format!("send {OWNER_DM} ")),
        "expiry reported in the DM: {calls:?}"
    );
}
