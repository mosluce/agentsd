//! Task 9.1: the chat and scheduled paths of the assembled platform go
//! through the tool loop (fake model provider, fake tool sandbox, in-memory
//! channel): reply, thread continuation, schedules in new conversations,
//! disabled agents, per-agent tools, rebinding, attachments, serialization
//! and shutdown; task 9.2 texts as seen by users.

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::sync::Arc;
use std::time::Duration;

use agents_agent_loop::testing::{text_response, tool_use_response};
use agents_core::channel::Attachment;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::tool::{Tool, ToolContext, ToolFatal, ToolOutput};
use agents_model::ProviderError;
use agentsd::messages;
use chrono::{Duration as ChronoDuration, Utc};
use common::*;
use serde_json::{Value, json};

#[tokio::test]
async fn message_gets_the_model_reply_and_is_metered() {
    let p = Platform::new().await;
    p.bind("chan-a", "agent-a").await;
    p.provider.push_response(text_response("Hello from A"));
    let reply = p.say("chan-a", "t1", "hi there").await;
    assert_eq!(reply, "Hello from A");

    let reqs = p.requests();
    assert_eq!(reqs.len(), 1);
    let req = &reqs[0];
    assert_eq!(req.model, MODEL);
    let msgs = messages_json(req);
    assert!(msgs.contains("hi there"), "{msgs}");
    assert!(msgs.contains("message from: Mos"), "sender name: {msgs}");
    assert!(msgs.contains("current time:"), "{msgs}");
    let system = serde_json::to_string(&req.system).unwrap();
    assert!(system.contains("You are agent-a."), "{system}");

    // 100 in / 10 out at 4 / 20 USD per MTok = 400 + 200 micro-USD.
    let now = Utc::now();
    let usage = p
        .store
        .usage_summary(&id("agent-a"), now - ChronoDuration::hours(1), now)
        .await
        .unwrap();
    assert_eq!(usage.calls, 1);
    assert_eq!(usage.input_tokens, 100);
    assert_eq!(usage.cost_micros, 600);
}

/// workspace-timezone D2: every run reads the workspace time zone when it
/// starts; a change applies to the next run, earlier messages keep their
/// text, and system prompt and tools never carry the zone.
#[tokio::test]
async fn workspace_time_zone_reaches_chat_and_scheduled_runs() {
    let p = Platform::new().await;
    p.bind("chan-a", "agent-a").await;
    let last_user_text = |req: &agents_model::MessagesRequest| {
        serde_json::to_string(req.messages.last().unwrap()).unwrap()
    };

    // Not set: UTC with the weekday, no "unknown" note.
    p.provider.push_response(text_response("a1"));
    p.say("chan-a", "t1", "first").await;
    let first = last_user_text(&p.requests()[0]);
    assert!(first.contains("Z ("), "{first}");
    assert!(first.contains(", UTC)"), "{first}");
    assert!(!first.to_lowercase().contains("unknown"), "{first}");

    p.store
        .tenant(agents_core::testing::TEST_TENANT_ID)
        .set_timezone(Some("Europe/Berlin"))
        .await
        .unwrap();

    // Next message in the same thread: the new zone; history unchanged.
    p.provider.push_response(text_response("a2"));
    p.say("chan-a", "t1", "second").await;
    let reqs = p.requests();
    let second = last_user_text(&reqs[1]);
    assert!(second.contains("+01:00 ("), "{second}");
    assert!(second.contains(", Europe/Berlin)"), "{second}");
    let earlier = serde_json::to_string(&reqs[1].messages[0]).unwrap();
    assert!(earlier.contains(", UTC)"), "{earlier}");
    assert!(!earlier.contains("Europe/Berlin"), "{earlier}");

    // Scheduled runs too.
    let schedule = p.add_schedule("agent-a", "chan-a", "daily").await;
    p.provider.push_response(text_response("summary"));
    p.run_schedule_now("agent-a", schedule).await;
    let reqs = p.requests();
    let scheduled = last_user_text(&reqs[2]);
    assert!(scheduled.contains(", Europe/Berlin)"), "{scheduled}");

    // System prompt and tools are the same with and without the zone
    // (the tool descriptions use Asia/Taipei as an example, hence Berlin).
    assert_eq!(reqs[0].system, reqs[1].system);
    assert_eq!(reqs[0].tools, reqs[1].tools);
    let fixed = serde_json::to_string(&(&reqs[1].system, &reqs[1].tools)).unwrap();
    assert!(!fixed.contains("Europe/Berlin"), "{fixed}");
}

#[tokio::test]
async fn second_message_in_a_thread_sees_the_first() {
    let p = Platform::new().await;
    p.bind("chan-a", "agent-a").await;
    p.provider.push_response(text_response("first answer"));
    p.provider.push_response(text_response("second answer"));
    p.provider.push_response(text_response("other thread"));
    p.say("chan-a", "t1", "first question").await;
    assert_eq!(
        p.say("chan-a", "t1", "second question").await,
        "second answer"
    );
    p.say("chan-a", "t2", "unrelated").await;

    let reqs = p.requests();
    assert_eq!(reqs[1].messages.len(), 3);
    let second = messages_json(&reqs[1]);
    for needle in ["first question", "first answer", "second question"] {
        assert!(second.contains(needle), "{needle}: {second}");
    }
    // Another thread is another conversation.
    assert_eq!(reqs[2].messages.len(), 1);
    assert!(!messages_json(&reqs[2]).contains("first question"));
}

#[tokio::test]
async fn rebound_channel_does_not_reuse_the_other_agents_history() {
    let p = Platform::new().await;
    p.bind("chan", "agent-a").await;
    p.provider.push_response(text_response("A says hi"));
    p.say("chan", "t1", "secret plan of A").await;

    p.bind("chan", "agent-b").await;
    p.provider.push_response(text_response("B here"));
    assert_eq!(p.say("chan", "t1", "hello B").await, "B here");
    let reqs = p.requests();
    let b = &reqs[1];
    assert_eq!(b.messages.len(), 1);
    let text = format!(
        "{}{}",
        messages_json(b),
        serde_json::to_string(&b.system).unwrap()
    );
    assert!(
        !text.contains("secret plan of A") && !text.contains("A says hi"),
        "{text}"
    );
    assert!(text.contains("You are agent-b."));
}

#[tokio::test]
async fn disabled_agent_never_calls_the_model_or_starts_a_sandbox() {
    let sandbox = Arc::new(FakeToolSandbox::new());
    let p = Platform::with(Options {
        agents: agent_toml("agent-a", "disabled = true"),
        sandbox: Some(sandbox.clone()),
        ..Options::default()
    })
    .await;
    p.bind("chan", "agent-a").await;
    p.provider.push_response(text_response("must not be used"));
    let reply = p.say("chan", "t1", "hello").await;
    assert_eq!(reply, messages::agent_disabled(&id("agent-a")));
    assert_eq!(p.provider.request_count(), 0);
    assert!(sandbox.started().is_empty());
}

#[tokio::test]
async fn unbound_channel_gets_a_hint_without_a_model_call() {
    let p = Platform::new().await;
    assert_eq!(p.say("nowhere", "t", "hi").await, messages::NOT_BOUND);
    assert_eq!(p.provider.request_count(), 0);
}

#[tokio::test]
async fn schedule_runs_in_a_new_conversation_and_its_thread_continues_it() {
    let p = Platform::new().await;
    p.bind("chan-a", "agent-a").await;
    // An existing chat conversation must not leak into the scheduled run.
    p.provider.push_response(text_response("chat answer"));
    p.say("chan-a", "t1", "chat question").await;

    let schedule = p
        .add_schedule("agent-a", "chan-a", "daily summary please")
        .await;
    p.provider.push_response(text_response("the summary"));
    p.run_schedule_now("agent-a", schedule).await;
    let reqs = p.requests();
    let run = &reqs[1];
    assert_eq!(
        run.messages.len(),
        1,
        "scheduled runs start a new conversation"
    );
    let text = messages_json(run);
    assert!(text.contains("daily summary please"), "{text}");
    assert!(!text.contains("chat question"), "{text}");
    let delivered = p.sent_texts().last().unwrap().clone();
    assert!(delivered.contains(&schedule.to_string()), "{delivered}");
    assert!(delivered.ends_with("the summary"), "{delivered}");

    // FakeChannel names the first new conversation `conv-1`: a reply there
    // continues the scheduled run's conversation.
    p.provider.push_response(text_response("follow-up answer"));
    p.say("chan-a", "conv-1", "tell me more").await;
    let follow = &p.requests()[2];
    assert_eq!(follow.messages.len(), 3);
    assert!(messages_json(follow).contains("the summary"));

    // The next run of the same schedule starts fresh again.
    p.provider.push_response(text_response("second summary"));
    p.run_schedule_now("agent-a", schedule).await;
    assert_eq!(p.requests()[3].messages.len(), 1);
}

#[tokio::test]
async fn failed_scheduled_run_reports_a_plain_text() {
    let p = Platform::new().await;
    let schedule = p.add_schedule("agent-a", "chan-a", "do it").await;
    p.provider.push_error(
        ProviderError::QuotaExhausted("credit balance is too low sk-ant-SECRET".into()),
        vec![],
    );
    p.run_schedule_now("agent-a", schedule).await;
    let delivered = p.sent_texts().last().unwrap().clone();
    assert!(
        delivered.ends_with(messages::QUOTA_EXHAUSTED),
        "{delivered}"
    );
    assert!(!delivered.contains("SECRET"), "{delivered}");
    let runs = p
        .store
        .list_runs(&id("agent-a"), schedule, 10)
        .await
        .unwrap();
    assert_eq!(runs[0].status, agents_store::RunStatus::Failed);
    assert!(runs[0].detail.contains("quota"), "{}", runs[0].detail);
}

#[tokio::test]
async fn provider_failures_are_answered_in_plain_words() {
    let p = Platform::new().await;
    p.bind("chan", "agent-a").await;
    let cases = [
        (
            ProviderError::Transient {
                retry_after: None,
                message: "overloaded_error".into(),
            },
            messages::MODEL_UNAVAILABLE,
        ),
        (
            ProviderError::Auth("invalid x-api-key sk-ant-SECRET".into()),
            messages::PROVIDER_MISCONFIGURED,
        ),
        (
            ProviderError::QuotaExhausted("billing".into()),
            messages::QUOTA_EXHAUSTED,
        ),
    ];
    for (i, (error, expected)) in cases.into_iter().enumerate() {
        p.provider.push_error(error, vec![]);
        let reply = p.say("chan", &format!("t{i}"), "hi").await;
        assert_eq!(reply, expected);
    }
}

#[tokio::test]
async fn sandbox_tools_run_in_the_agents_sandbox() {
    let sandbox = Arc::new(FakeToolSandbox::new());
    sandbox.push_output(0, "hello from sandbox\n");
    let p = Platform::with(Options {
        sandbox: Some(sandbox.clone()),
        ..Options::default()
    })
    .await;
    p.bind("chan", "agent-a").await;
    p.provider.push_response(tool_use_response(&[(
        "c1",
        "bash",
        json!({"command": "echo hello"}),
    )]));
    p.provider.push_response(text_response("done"));
    assert_eq!(p.say("chan", "t", "run echo").await, "done");

    let started = sandbox.started();
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].agent, id("agent-a"));
    assert!(sandbox.live_sessions() == 0, "the run's sandbox is stopped");
    let result = last_tool_result_text(&p.requests()[1]);
    assert!(result.contains("hello from sandbox"), "{result}");
}

/// A stand-in for a connector tool.
struct NamedTool(&'static str);

#[async_trait::async_trait]
impl Tool for NamedTool {
    fn name(&self) -> &str {
        self.0
    }
    fn definition(&self) -> Value {
        json!({"name": self.0, "description": "test", "input_schema": {"type": "object"}})
    }
    async fn call(&self, _ctx: &ToolContext<'_>, _input: Value) -> Result<ToolOutput, ToolFatal> {
        Ok(ToolOutput::ok("ok"))
    }
}

#[tokio::test]
async fn each_agent_gets_only_its_own_tools() {
    let p = Platform::with(Options {
        extra: "[google]\nclient_id = \"c\"\napi_key = \"k\"\nproject_number = \"1\"\n".into(),
        agents: format!(
            "{}{}",
            agent_toml("agent-a", "connectors = [\"gdrive\"]"),
            agent_toml("agent-b", "")
        ),
        gdrive_tools: Some(vec![Arc::new(NamedTool("gdrive_list_files"))]),
        ..Options::default()
    })
    .await;
    p.bind("chan-a", "agent-a").await;
    p.bind("chan-b", "agent-b").await;
    p.provider.push_response(text_response("a"));
    p.provider.push_response(text_response("b"));
    p.say("chan-a", "t", "hi").await;
    p.say("chan-b", "t", "hi").await;
    let reqs = p.requests();
    let a = tool_names(&reqs[0]);
    let b = tool_names(&reqs[1]);
    assert!(a.contains(&"bash".to_owned()), "{a:?}");
    assert!(
        a.contains(&"str_replace_based_edit_tool".to_owned()),
        "{a:?}"
    );
    assert!(a.contains(&"gdrive_list_files".to_owned()), "{a:?}");
    assert!(b.contains(&"bash".to_owned()), "{b:?}");
    assert!(!b.iter().any(|n| n.starts_with("gdrive")), "{b:?}");
}

#[tokio::test]
async fn messages_of_one_thread_are_processed_one_after_another() {
    let p = Arc::new(Platform::new().await);
    p.bind("chan", "agent-a").await;
    p.provider.push_response(text_response("one"));
    p.provider.push_response(text_response("two"));
    let chat = p.assembly.chat.clone();
    let (first, second) = tokio::join!(
        chat.handle_for(
            agents_core::testing::TEST_TENANT_ID,
            message("chan", "t", "message one")
        ),
        chat.handle_for(
            agents_core::testing::TEST_TENANT_ID,
            message("chan", "t", "message two")
        ),
    );
    let _ = (first, second);
    let reqs = p.requests();
    assert_eq!(reqs.len(), 2);
    // The later run saw the complete earlier exchange: no interleaving.
    assert_eq!(reqs[0].messages.len(), 1);
    assert_eq!(reqs[1].messages.len(), 3);
    let roles: Vec<_> = reqs[1]
        .messages
        .iter()
        .map(|m| m["role"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(roles, ["user", "assistant", "user"]);
}

#[tokio::test]
async fn shutdown_cancels_a_run_in_progress() {
    let p = Arc::new(Platform::new().await);
    p.bind("chan", "agent-a").await;
    p.provider.push_hang();
    let run = {
        let p = p.clone();
        tokio::spawn(async move { p.say("chan", "t", "long task").await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    p.cancel.send_replace(true);
    let reply = tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply, messages::CANCELLED);
    assert_eq!(p.provider.dropped_hangs(), 1);
}

#[tokio::test]
async fn attachments_are_saved_in_the_workspace_and_named_in_the_prompt() {
    let app = axum::Router::new().route(
        "/files/report.txt",
        axum::routing::get(|| async { "quarterly numbers" }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let p = Platform::new().await;
    p.bind("chan", "agent-a").await;
    p.provider.push_response(text_response("got it"));
    let mut msg = message("chan", "t", "please read this");
    msg.attachments = vec![Attachment {
        filename: "report.txt".into(),
        url: format!("http://{addr}/files/report.txt"),
        size: 17,
    }];
    p.assembly
        .chat
        .handle_for(agents_core::testing::TEST_TENANT_ID, msg)
        .await;
    let text = messages_json(&p.requests()[0]);
    assert!(text.contains("/workspace/"), "{text}");
    assert!(text.contains("report.txt"), "{text}");

    let workspace = p.agent("agent-a").workspace_dir;
    let found = walk(&workspace)
        .into_iter()
        .find(|f| {
            f.file_name()
                .is_some_and(|n| n.to_string_lossy().contains("report"))
        })
        .expect("attachment saved in the agent's workspace");
    assert_eq!(std::fs::read_to_string(found).unwrap(), "quarterly numbers");
    // Nothing landed in the other agent's workspace.
    assert!(walk(&p.agent("agent-b").workspace_dir).is_empty());
}

fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in entries.flatten() {
        let path = e.path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else {
            out.push(path);
        }
    }
    out
}

/// skill-direct-apply 2.2: a skill change made in a chat run is refused
/// for a sender who is not a workspace member, and applied at once for a
/// member, recorded with the author, their display name, the conversation
/// and the start of the message, all from the message (the model gives
/// none of them). Nothing but the agent's reply goes into the conversation.
#[tokio::test]
async fn skill_change_requester_and_origin_come_from_the_message() {
    let p = Platform::new().await;
    p.bind("chan-a", "agent-a").await;
    let text = format!("please remember this for every group: {}", "長".repeat(300));
    let write = || {
        tool_use_response(&[(
            "tu1",
            agentsd::skill_tools::SKILL_WRITE,
            json!({
                "action": "create",
                "name": "shorthand",
                "description": "When a customer uses shorthand",
                "body": "the usual = 10 boxes of A"
            }),
        )])
    };
    let tenant = p.store.tenant(agents_core::testing::TEST_TENANT_ID);
    let agent = p.agent("agent-a").key;

    // u1 is not a member yet: refused, nothing saved.
    p.provider.push_response(write());
    p.provider
        .push_response(text_response("Only an owner or admin can do that."));
    p.assembly
        .chat
        .handle_for(
            agents_core::testing::TEST_TENANT_ID,
            message("chan-a", "t1", &text),
        )
        .await;
    let result = last_tool_result_text(&p.requests()[1]);
    assert!(result.contains("owner or admin"), "{result}");
    assert!(tenant.skill_index(agent).await.unwrap().is_empty());

    // As an admin: in effect at once.
    tenant
        .add_member("u1", agents_core::TenantRole::Admin)
        .await
        .unwrap();
    p.provider.push_response(write());
    p.provider.push_response(text_response("Saved."));
    p.assembly
        .chat
        .handle_for(
            agents_core::testing::TEST_TENANT_ID,
            message("chan-a", "t1", &text),
        )
        .await;
    let result = last_tool_result_text(&p.requests()[3]);
    assert!(result.contains("in effect"), "{result}");
    assert_eq!(tenant.skill_index(agent).await.unwrap().len(), 1);

    let page = tenant
        .agent_skill_revisions(agent, &agents_store::SkillRevisionFilter::default())
        .await
        .unwrap();
    assert_eq!(page.revisions.len(), 1);
    let r = &page.revisions[0];
    assert_eq!(r.actor_id, "u1");
    assert_eq!(r.actor_name.as_deref(), Some("Mos"));
    assert_eq!(r.actor_role, Some(agents_core::TenantRole::Admin));
    let o = r.chat.as_ref().unwrap();
    assert_eq!(o.channel_kind, agents_core::testing::FakeChannel::KIND);
    assert_eq!(o.channel_id.as_deref(), Some("chan-a"));
    assert_eq!(o.thread_id.as_deref(), Some("t1"));
    let excerpt: String = text.chars().take(200).collect();
    assert_eq!(o.source_excerpt.as_deref(), Some(excerpt.as_str()));

    // Only the two replies went into the thread.
    let sent = p.channel.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert!(sent[0].1.text.contains("owner or admin"));
    assert!(sent[1].1.text.contains("Saved."));
}
