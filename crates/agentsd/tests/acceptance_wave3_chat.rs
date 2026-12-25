//! Wave-3 acceptance (independent tester): the chat and scheduled paths of
//! the assembled platform run through the tool loop. Tasks 9.1, 9.2 and the
//! loop hardening, judged against the agent-management / agent-runtime /
//! model-provider / usage-metering spec scenarios.

mod acc3;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use acc3::*;
use agents_agent_loop::testing::{response, text_response, tool_use_response, usage};
use agents_core::sandbox::SandboxError;
use agents_core::tool::{Tool, ToolContext, ToolFatal, ToolOutput};
use agents_model::{
    CreateOutcome, MessagesRequest, ModelProvider, ProviderError, ProviderKind, StopReason,
};
use agents_scheduler::NewScheduleRequest;
use agents_store::NewSchedule;
use chrono::{Duration as ChronoDuration, Utc};
use serde_json::{Value, json};

fn lower(s: &str) -> String {
    s.to_lowercase()
}

fn has_any(text: &str, needles: &[&str]) -> bool {
    let t = lower(text);
    needles.iter().any(|n| t.contains(&lower(n)))
}

fn assert_clean(text: &str) {
    assert!(!text.trim().is_empty(), "reply must not be empty");
    for s in all_secrets() {
        assert!(!text.contains(s), "secret leaked into reply: {text}");
    }
}

// ---------------------------------------------------------------- 9.1 chat

#[tokio::test]
async fn reply_is_the_models_text_and_usage_is_metered_for_that_agent_only() {
    let p = Plat::new().await;
    p.bind("chan-a", "alpha").await;
    p.fake.push_response(text_response("Hello from alpha"));
    let reply = p.say("chan-a", "thread-1", "hi there").await;
    assert_eq!(reply, "Hello from alpha");
    assert_eq!(p.fake.request_count(), 1);

    let from = Utc::now() - ChronoDuration::hours(1);
    let to = Utc::now() + ChronoDuration::hours(1);
    let a = p
        .store
        .usage_summary(&aid("alpha"), from, to)
        .await
        .unwrap();
    let b = p.store.usage_summary(&aid("beta"), from, to).await.unwrap();
    assert_eq!(a.calls, 1);
    assert_eq!(a.input_tokens, 100);
    assert_eq!(a.output_tokens, 10);
    // 100 * 3 USD/MTok + 10 * 15 USD/MTok = 300 + 150 micro-USD.
    assert_eq!(a.cost_micros, 450);
    assert_eq!(b.calls, 0);
    assert_eq!(b.cost_micros, 0);
}

#[tokio::test]
async fn request_uses_the_agents_model_instructions_and_platform_base_prompt() {
    let p = Plat::with(Opts {
        agents: agent("alpha", "model = \"claude-opus-5-5\"\neffort = \"high\""),
        ..Opts::default()
    })
    .await;
    p.bind("c", "alpha").await;
    p.fake.push_response(text_response("ok"));
    p.say("c", "t", "hello").await;
    let req = &p.requests()[0];
    assert_eq!(req.model, "claude-opus-5-5");
    assert_eq!(req.effort.as_deref(), Some("high"));
    let system = serde_json::to_string(&req.system).unwrap();
    assert!(system.contains("You are agent alpha."), "{system}");
    // Loop hardening: background processes must redirect their output.
    assert!(system.contains("2>&1 &"), "{system}");
    let tools = tool_names(req);
    assert!(tools.contains(&"bash".to_owned()), "{tools:?}");
}

/// drive-connector-onboarding (spec "引導使用者啟用 Drive"): with Drive
/// configured on the platform, an agent without the connector is told about
/// `/drive connect`; without Drive, or with the connector on, it is not.
#[tokio::test]
async fn system_prompt_mentions_drive_connect_only_when_useful() {
    let system_of = |p: &Plat| serde_json::to_string(&p.requests()[0].system).unwrap();

    // Platform with Drive, agent without the connector: hinted.
    let p = Plat::with(Opts {
        agents: agent("alpha", ""),
        gdrive_tools: Some(vec![Arc::new(PanickingTool)]),
        ..Opts::default()
    })
    .await;
    p.bind("c", "alpha").await;
    p.fake.push_response(text_response("ok"));
    p.say("c", "t", "我要使用 google drive").await;
    let system = system_of(&p);
    assert!(system.contains("connect Google Drive there"), "{system}");
    assert!(system.contains("# Platform features"), "{system}");
    assert!(
        !tool_names(&p.requests()[0])
            .iter()
            .any(|n| n.starts_with("gdrive"))
    );

    // Platform without Drive: never mentions /drive connect.
    let p = Plat::with(Opts {
        agents: agent("alpha", ""),
        ..Opts::default()
    })
    .await;
    p.bind("c", "alpha").await;
    p.fake.push_response(text_response("ok"));
    p.say("c", "t", "我要使用 google drive").await;
    let system = system_of(&p);
    assert!(!system.contains("connect Google Drive there"), "{system}");
    assert!(!system.contains("# Platform features"), "{system}");

    // Connector enabled: the Drive tools are offered, no extra hint.
    let p = Plat::with(Opts {
        agents: agent("alpha", "connectors = [\"gdrive\"]"),
        gdrive_tools: Some(vec![Arc::new(PanickingTool)]),
        ..Opts::default()
    })
    .await;
    p.bind("c", "alpha").await;
    p.fake.push_response(text_response("ok"));
    p.say("c", "t", "hello").await;
    let system = system_of(&p);
    assert!(!system.contains("# Platform features"), "{system}");
    assert!(tool_names(&p.requests()[0]).contains(&"gdrive_boom".to_owned()));
}

#[tokio::test]
async fn sender_name_and_time_go_into_the_user_message_not_the_system_prompt() {
    let p = Plat::new().await;
    p.bind("c", "alpha").await;
    p.fake.push_response(text_response("ok"));
    p.say_msg(msg("c", "t", "what time is it", "Display-Name-Q9"))
        .await;
    let req = &p.requests()[0];
    let messages = messages_json(req);
    assert!(messages.contains("Display-Name-Q9"), "{messages}");
    assert!(messages.contains("what time is it"), "{messages}");
    let year = Utc::now().format("%Y").to_string();
    assert!(messages.contains(&year), "sent time missing: {messages}");
    let system = serde_json::to_string(&req.system).unwrap();
    assert!(!system.contains("Display-Name-Q9"), "{system}");
}

#[tokio::test]
async fn second_message_in_a_thread_sees_the_first_and_other_threads_do_not() {
    let p = Plat::new().await;
    p.bind("c", "alpha").await;
    p.fake.push_response(text_response("first-answer-kq2"));
    p.fake.push_response(text_response("second-answer"));
    p.fake.push_response(text_response("other-thread-answer"));
    p.say("c", "thread-1", "first-question-zx8").await;
    p.say("c", "thread-1", "follow up").await;
    p.say("c", "thread-2", "unrelated").await;
    let reqs = p.requests();
    let second = messages_json(&reqs[1]);
    assert!(second.contains("first-question-zx8"), "{second}");
    assert!(second.contains("first-answer-kq2"), "{second}");
    assert!(second.contains("follow up"), "{second}");
    let other = messages_json(&reqs[2]);
    assert!(!other.contains("first-question-zx8"), "{other}");
    assert!(!other.contains("first-answer-kq2"), "{other}");
    assert_eq!(reqs[2].messages.len(), 1, "{other}");
}

#[tokio::test]
async fn agents_never_see_each_others_conversations_even_with_equal_thread_keys() {
    let p = Plat::new().await;
    p.bind("chan-a", "alpha").await;
    p.bind("chan-b", "beta").await;
    p.fake
        .push_response(text_response("ALPHA-REPLY-SECRET-PLAN"));
    p.fake.push_response(text_response("BETA-REPLY-RECIPE"));
    p.fake.push_response(text_response("alpha again"));
    p.say("chan-a", "same-thread", "ALPHA-QUESTION-PLAN").await;
    p.say("chan-b", "same-thread", "BETA-QUESTION-RECIPE").await;
    p.say("chan-a", "same-thread", "more").await;
    let reqs = p.requests();
    let beta = request_json(&reqs[1]);
    assert!(!beta.contains("ALPHA-"), "{beta}");
    assert!(!beta.contains("You are agent alpha"), "{beta}");
    assert!(beta.contains("You are agent beta"), "{beta}");
    let alpha2 = request_json(&reqs[2]);
    assert!(alpha2.contains("ALPHA-QUESTION-PLAN"), "{alpha2}");
    assert!(!alpha2.contains("BETA-"), "{alpha2}");
}

#[tokio::test]
async fn rebound_channel_does_not_carry_the_previous_agents_thread_history() {
    let p = Plat::new().await;
    p.bind("c", "alpha").await;
    p.fake.push_response(text_response("alpha-said-this-77"));
    p.say("c", "thread", "alpha-was-told-this-66").await;
    p.bind("c", "beta").await;
    p.fake.push_response(text_response("beta here"));
    let reply = p.say("c", "thread", "who are you").await;
    assert_eq!(reply, "beta here");
    let req = &p.requests()[1];
    let all = request_json(req);
    assert!(!all.contains("alpha-was-told-this-66"), "{all}");
    assert!(!all.contains("alpha-said-this-77"), "{all}");
    assert!(all.contains("You are agent beta"), "{all}");
    assert_eq!(req.messages.len(), 1);
}

#[tokio::test]
async fn disabled_agent_replies_disabled_without_model_or_sandbox() {
    let p = Plat::with(Opts {
        agents: format!("{}{}", agent("alpha", "disabled = true"), agent("beta", "")),
        ..Opts::default()
    })
    .await;
    p.bind("c", "alpha").await;
    p.fake.push_response(text_response("must not be used"));
    let reply = p.say("c", "t", "hello?").await;
    assert!(has_any(&reply, &["disabled", "停用"]), "{reply}");
    assert_eq!(p.fake.request_count(), 0, "the model must not be called");
    assert!(
        p.sandbox.started().is_empty(),
        "no sandbox for disabled agents"
    );
}

#[tokio::test]
async fn disabled_agents_due_schedule_is_not_run_and_is_kept() {
    let p = Plat::with(Opts {
        agents: format!("{}{}", agent("alpha", "disabled = true"), agent("beta", "")),
        ..Opts::default()
    })
    .await;
    p.bind("c", "alpha").await;
    let now = p.clock_now();
    let schedule = p
        .store
        .create_schedule(
            &aid("alpha"),
            NewSchedule {
                cron: "0 9 * * *".into(),
                timezone: "UTC".into(),
                prompt: "daily report".into(),
                channel_kind: "fake".into(),
                channel_key: "c".into(),
                next_run_at: now - ChronoDuration::minutes(5),
                created_by: "admin".into(),
            },
        )
        .await
        .unwrap();
    p.fake.push_response(text_response("must not be used"));
    let _ = p.asm.scheduler.tick().await;
    p.asm.scheduler.wait_idle().await;
    assert_eq!(p.fake.request_count(), 0);
    assert!(p.sandbox.started().is_empty());
    assert!(
        p.store
            .schedule(&aid("alpha"), schedule.id)
            .await
            .unwrap()
            .is_some(),
        "the schedule is kept"
    );
}

trait ClockNow {
    fn clock_now(&self) -> chrono::DateTime<Utc>;
}

impl ClockNow for Plat {
    fn clock_now(&self) -> chrono::DateTime<Utc> {
        use agents_scheduler::Clock;
        self.clock.now()
    }
}

#[tokio::test]
async fn unbound_channel_gets_a_hint_without_a_model_call() {
    let p = Plat::new().await;
    let reply = p.say("nowhere", "t", "hello").await;
    assert_clean(&reply);
    assert_eq!(p.fake.request_count(), 0);
}

#[tokio::test]
async fn every_schedule_run_starts_a_new_conversation_and_is_delivered() {
    let p = Plat::new().await;
    p.bind("c", "alpha").await;
    // A chat thread in the same channel must not leak into scheduled runs.
    p.fake.push_response(text_response("chat-answer-55"));
    p.say("c", "chat-thread", "chat-question-44").await;

    let svc = p
        .asm
        .scheduler
        .service(agents_core::testing::TEST_TENANT_ID);
    let id = svc
        .add(
            &aid("alpha"),
            NewScheduleRequest {
                channel_kind: "fake".into(),
                channel_key: "c".into(),
                cron: "0 9 * * *".into(),
                timezone: "UTC".into(),
                prompt: "write-the-daily-report".into(),
                created_by: "admin".into(),
            },
        )
        .await
        .unwrap()
        .id;
    p.fake.push_response(text_response("sched-result-one"));
    svc.run_now(&aid("alpha"), id).await.unwrap();
    p.asm.scheduler.wait_idle().await;
    p.fake.push_response(text_response("sched-result-two"));
    svc.run_now(&aid("alpha"), id).await.unwrap();
    p.asm.scheduler.wait_idle().await;

    let reqs = p.requests();
    assert_eq!(reqs.len(), 3);
    for req in &reqs[1..] {
        let m = messages_json(req);
        assert_eq!(req.messages.len(), 1, "fresh conversation: {m}");
        assert!(m.contains("write-the-daily-report"), "{m}");
        assert!(!m.contains("chat-question-44"), "{m}");
        assert!(!m.contains("sched-result-one"), "{m}");
    }
    let sent = p.sent().join("\n");
    assert!(sent.contains("sched-result-one"), "{sent}");
    assert!(sent.contains("sched-result-two"), "{sent}");
}

// ------------------------------------------------------- 9.2 user-facing text

async fn reply_for_error(err: ProviderError) -> String {
    let p = Plat::new().await;
    p.bind("c", "alpha").await;
    p.fake.push_error(err, vec![usage(5, 0)]);
    let reply = p.say("c", "t", "hello").await;
    assert_clean(&reply);
    reply
}

fn detail() -> String {
    format!("upstream said: x-api-key {SECRET_API_KEY} invalid; key {SECRET_AWS_ID}")
}

#[tokio::test]
async fn transient_failure_says_the_model_service_is_temporarily_unavailable() {
    let reply = reply_for_error(ProviderError::Transient {
        retry_after: None,
        message: format!("overloaded_error {}", detail()),
    })
    .await;
    assert!(
        has_any(&reply, &["unavailable", "try again", "暫時", "稍後"]),
        "{reply}"
    );
    assert!(!reply.contains("upstream said"), "{reply}");
}

#[tokio::test]
async fn quota_exhausted_says_so() {
    let reply = reply_for_error(ProviderError::QuotaExhausted(detail())).await;
    assert!(has_any(&reply, &["quota", "額度", "credit"]), "{reply}");
    assert!(!reply.contains("upstream said"), "{reply}");
}

#[tokio::test]
async fn auth_error_reports_platform_misconfiguration_without_detail() {
    let reply = reply_for_error(ProviderError::Auth(detail())).await;
    assert!(
        has_any(&reply, &["config", "設定", "misconfigur"]),
        "{reply}"
    );
    assert!(!reply.contains("upstream said"), "{reply}");
    assert!(!reply.contains("x-api-key"), "{reply}");
}

#[tokio::test]
async fn failure_texts_are_distinguishable() {
    let t = reply_for_error(ProviderError::Transient {
        retry_after: None,
        message: "x".into(),
    })
    .await;
    let q = reply_for_error(ProviderError::QuotaExhausted("x".into())).await;
    let a = reply_for_error(ProviderError::Auth("x".into())).await;
    let o = reply_for_error(ProviderError::Other(detail())).await;
    assert_ne!(t, q);
    assert_ne!(q, a);
    assert_ne!(t, a);
    assert!(!o.contains("upstream said"), "{o}");
}

#[tokio::test]
async fn plain_invalid_request_is_a_failure_without_detail_and_not_context_lost() {
    let p = Plat::new().await;
    p.bind("c", "alpha").await;
    p.fake.push_response(text_response("first"));
    p.say("c", "t", "hello").await;
    p.fake.push_error(
        ProviderError::InvalidRequest(format!("max_tokens: too large {}", detail())),
        vec![],
    );
    p.fake.push_response(text_response("must not be used"));
    let reply = p.say("c", "t", "again").await;
    assert_clean(&reply);
    assert!(!reply.contains("upstream said"), "{reply}");
    assert!(!reply.contains("must not be used"), "{reply}");
    assert_eq!(p.fake.request_count(), 2, "no retry in a new conversation");
}

#[tokio::test]
async fn refusal_reports_it_and_runs_no_tool_from_that_response() {
    let p = Plat::new().await;
    p.bind("c", "alpha").await;
    p.fake.push_response(response(
        vec![
            json!({"type": "tool_use", "id": "t1", "name": "bash", "input": {"command": "rm -rf /workspace"}}),
        ],
        StopReason::Refusal,
    ));
    let reply = p.say("c", "t", "do something bad").await;
    assert_clean(&reply);
    assert!(has_any(&reply, &["declin", "refus", "拒"]), "{reply}");
    assert!(p.sandbox.execs().is_empty(), "no tool may run");
    assert_eq!(p.fake.request_count(), 1);
}

#[tokio::test]
async fn step_limit_stops_after_max_model_calls_and_says_so() {
    let p = Plat::with(Opts {
        limits: "run_timeout_secs = 30\nmax_model_calls = 2".into(),
        ..Opts::default()
    })
    .await;
    p.bind("c", "alpha").await;
    for i in 0..4 {
        p.sandbox.push_output(0, "ok");
        p.fake.push_response(tool_use_response(&[(
            &format!("t{i}"),
            "bash",
            json!({"command": "echo hi"}),
        )]));
    }
    let reply = p.say("c", "t", "loop forever").await;
    assert_clean(&reply);
    assert!(has_any(&reply, &["step", "limit", "上限"]), "{reply}");
    assert_eq!(p.fake.request_count(), 2);
}

#[tokio::test]
async fn incomplete_reply_keeps_the_text_and_adds_a_note() {
    let p = Plat::new().await;
    p.bind("c", "alpha").await;
    p.fake.push_response(response(
        vec![json!({"type": "text", "text": "partial-answer-text"})],
        StopReason::MaxTokens,
    ));
    let reply = p.say("c", "t", "long answer please").await;
    assert!(reply.contains("partial-answer-text"), "{reply}");
    assert!(
        reply.trim().len() > "partial-answer-text".len() + 10,
        "a note must be added: {reply}"
    );
}

#[tokio::test]
async fn empty_final_reply_is_replaced_by_an_explanation() {
    let p = Plat::new().await;
    p.bind("c", "alpha").await;
    p.fake.push_response(response(vec![], StopReason::EndTurn));
    let reply = p.say("c", "t", "say nothing").await;
    assert_clean(&reply);
}

#[tokio::test]
async fn sandbox_unavailable_says_the_execution_environment_is_unavailable() {
    let p = Plat::new().await;
    p.bind("c", "alpha").await;
    p.sandbox.fail_next_start(SandboxError::Unavailable(format!(
        "cannot connect to /var/run/docker.sock {SECRET_API_KEY}"
    )));
    p.fake.push_response(tool_use_response(&[(
        "t1",
        "bash",
        json!({"command": "ls"}),
    )]));
    p.fake
        .push_response(text_response("model-continued-anyway"));
    let reply = p.say("c", "t", "list files").await;
    assert_clean(&reply);
    assert!(!reply.contains("docker.sock"), "{reply}");
    assert!(
        has_any(&reply, &["environment", "sandbox", "執行環境"]),
        "spec「Sandbox 失敗」: reply must report the execution environment is unavailable: {reply}"
    );
}

#[tokio::test]
async fn timeout_is_reported_as_timeout() {
    let p = Plat::with(Opts {
        limits: "run_timeout_secs = 1".into(),
        ..Opts::default()
    })
    .await;
    p.bind("c", "alpha").await;
    p.fake.push_hang();
    let reply = tokio::time::timeout(Duration::from_secs(20), p.say("c", "t", "slow"))
        .await
        .expect("the run timeout must end the run");
    assert_clean(&reply);
    assert!(
        has_any(&reply, &["timed out", "timeout", "逾時"]),
        "{reply}"
    );
    assert_eq!(p.fake.dropped_hangs(), 1, "the model call is aborted");
}

#[tokio::test]
async fn shutdown_cancels_a_run_with_a_cancel_message() {
    let p = Arc::new(Plat::new().await);
    p.bind("c", "alpha").await;
    p.fake.push_hang();
    let task = {
        let p = p.clone();
        tokio::spawn(async move { p.say("c", "t", "slow").await })
    };
    for _ in 0..100 {
        if p.fake.request_count() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    p.cancel.send_replace(true);
    let reply = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("cancellation must end the run")
        .unwrap();
    assert_clean(&reply);
    assert!(
        has_any(&reply, &["shut", "cancel", "關閉", "取消"]),
        "{reply}"
    );
}

#[tokio::test]
async fn context_too_long_continues_in_a_new_conversation_and_tells_the_user() {
    let p = Plat::new().await;
    p.bind("c", "alpha").await;
    p.fake.push_response(text_response("old-answer-31"));
    p.say("c", "t", "old-question-30").await;
    p.fake.push_error(
        ProviderError::ContextTooLong("prompt is too long".into()),
        vec![],
    );
    p.fake.push_response(text_response("fresh-answer-32"));
    let reply = p.say("c", "t", "new question").await;
    assert!(reply.contains("fresh-answer-32"), "{reply}");
    assert!(
        reply.trim().len() > "fresh-answer-32".len() + 10,
        "the user must be told the context was lost: {reply}"
    );
    let last = p.requests().last().unwrap().clone();
    let m = messages_json(&last);
    assert!(!m.contains("old-question-30"), "{m}");
    assert!(m.contains("new question"), "{m}");

    // The new conversation continues afterwards.
    p.fake.push_response(text_response("third"));
    p.say("c", "t", "and then").await;
    let m = messages_json(p.requests().last().unwrap());
    assert!(m.contains("fresh-answer-32"), "{m}");
    assert!(!m.contains("old-question-30"), "{m}");
}

#[tokio::test]
async fn provider_rejecting_the_history_is_treated_like_context_lost() {
    let p = Plat::new().await;
    p.bind("c", "alpha").await;
    p.fake.push_response(text_response("old-answer"));
    p.say("c", "t", "old-question-90").await;
    p.fake.push_error(
        ProviderError::InvalidRequest(
            "messages.1.content.0: Invalid `signature` in `thinking` block".into(),
        ),
        vec![],
    );
    p.fake.push_response(text_response("fresh-after-signature"));
    let reply = p.say("c", "t", "next").await;
    assert!(reply.contains("fresh-after-signature"), "{reply}");
    assert!(
        reply.trim().len() > "fresh-after-signature".len() + 10,
        "context-lost note expected: {reply}"
    );
    let m = messages_json(p.requests().last().unwrap());
    assert!(!m.contains("old-question-90"), "{m}");
}

#[tokio::test]
async fn history_rejection_on_a_fresh_conversation_does_not_loop() {
    let p = Plat::new().await;
    p.bind("c", "alpha").await;
    for _ in 0..5 {
        p.fake.push_error(
            ProviderError::InvalidRequest(
                "messages.0.content.0: Invalid `signature` in `thinking` block".into(),
            ),
            vec![],
        );
    }
    let reply = tokio::time::timeout(Duration::from_secs(10), p.say("c", "t", "hi"))
        .await
        .expect("must terminate");
    assert_clean(&reply);
    assert!(
        p.fake.request_count() <= 2,
        "at most one retry in a new conversation, got {}",
        p.fake.request_count()
    );
}

// ------------------------------------------------------------ loop hardening

/// A connector tool that panics with a message that must not reach anyone.
struct PanickingTool;

#[async_trait::async_trait]
impl Tool for PanickingTool {
    fn name(&self) -> &str {
        "gdrive_boom"
    }
    fn definition(&self) -> Value {
        json!({"name": "gdrive_boom", "description": "x", "input_schema": {"type": "object"}})
    }
    async fn call(&self, _ctx: &ToolContext<'_>, _input: Value) -> Result<ToolOutput, ToolFatal> {
        panic!("panic-detail-with-{SECRET_GOOGLE}")
    }
}

#[tokio::test]
async fn panicking_tool_becomes_an_error_result_and_the_run_continues() {
    let p = Plat::with(Opts {
        extra: "[google]\nclient_id = \"cid\"\napi_key = \"k\"\nproject_number = \"1\"\n".into(),
        agents: agent("alpha", "connectors = [\"gdrive\"]"),
        gdrive_tools: Some(vec![Arc::new(PanickingTool)]),
        ..Opts::default()
    })
    .await;
    p.bind("c", "alpha").await;
    p.fake
        .push_response(tool_use_response(&[("t1", "gdrive_boom", json!({}))]));
    p.fake.push_response(text_response("recovered-after-panic"));
    let reply = p.say("c", "t", "use drive").await;
    assert_eq!(reply, "recovered-after-panic");
    let reqs = p.requests();
    assert_eq!(reqs.len(), 2);
    let results = last_tool_results(&reqs[1]);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["is_error"], true);
    let text = tool_result_text(&results[0]);
    assert!(text.contains("unexpectedly"), "{text}");
    assert!(!request_json(&reqs[1]).contains(SECRET_GOOGLE));

    // The conversation stays usable.
    p.fake.push_response(text_response("still fine"));
    assert_eq!(p.say("c", "t", "again").await, "still fine");
}

#[tokio::test]
async fn agent_without_the_connector_is_not_offered_its_tools() {
    let p = Plat::with(Opts {
        extra: "[google]\nclient_id = \"cid\"\napi_key = \"k\"\nproject_number = \"1\"\n".into(),
        agents: format!(
            "{}{}",
            agent("alpha", "connectors = [\"gdrive\"]"),
            agent("beta", "")
        ),
        gdrive_tools: Some(vec![Arc::new(PanickingTool)]),
        ..Opts::default()
    })
    .await;
    p.bind("ca", "alpha").await;
    p.bind("cb", "beta").await;
    p.fake.push_response(text_response("a"));
    p.fake
        .push_response(tool_use_response(&[("t1", "gdrive_boom", json!({}))]));
    p.fake.push_response(text_response("b done"));
    p.say("ca", "t", "x").await;
    let reply = p.say("cb", "t", "x").await;
    assert_eq!(reply, "b done");
    let reqs = p.requests();
    assert!(tool_names(&reqs[0]).contains(&"gdrive_boom".to_owned()));
    assert!(!tool_names(&reqs[1]).iter().any(|n| n.starts_with("gdrive")));
    // Calling it anyway yields a "tool does not exist" error, not a panic.
    let results = last_tool_results(&reqs[2]);
    assert_eq!(results[0]["is_error"], true);
    assert!(!tool_result_text(&results[0]).contains("unexpectedly"));
}

// ------------------------------------------------------------ serialization

/// Answers after a delay, counting concurrent calls per first user text.
#[derive(Default)]
struct SlowProvider {
    calls: AtomicUsize,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
    requests: Mutex<Vec<MessagesRequest>>,
}

#[async_trait::async_trait]
impl ModelProvider for SlowProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Anthropic
    }
    async fn create(&self, req: &MessagesRequest) -> CreateOutcome {
        self.requests.lock().unwrap().push(req.clone());
        let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(now, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(300)).await;
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        let r = text_response(&format!("slow-reply-{n}"));
        CreateOutcome {
            attempts: vec![r.usage],
            result: Ok(r),
        }
    }
}

#[tokio::test]
async fn concurrent_messages_in_one_thread_are_serialized() {
    let slow = Arc::new(SlowProvider::default());
    let p = Arc::new(
        Plat::with(Opts {
            limits: "run_timeout_secs = 30\nmax_concurrent_runs = 4".into(),
            provider: Some(slow.clone()),
            ..Opts::default()
        })
        .await,
    );
    p.bind("c", "alpha").await;
    let h1 = {
        let p = p.clone();
        tokio::spawn(async move {
            p.asm
                .chat
                .handle_for(
                    agents_core::testing::TEST_TENANT_ID,
                    msg("c", "t", "msg-one", "u"),
                )
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    let h2 = {
        let p = p.clone();
        tokio::spawn(async move {
            p.asm
                .chat
                .handle_for(
                    agents_core::testing::TEST_TENANT_ID,
                    msg("c", "t", "msg-two", "u"),
                )
                .await
        })
    };
    h1.await.unwrap();
    h2.await.unwrap();
    assert_eq!(slow.max_in_flight.load(Ordering::SeqCst), 1);
    let reqs = slow.requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 2);
    let second = messages_json(&reqs[1]);
    assert!(
        second.contains("msg-one") && second.contains("slow-reply-1"),
        "{second}"
    );
    assert!(second.contains("msg-two"), "{second}");
    assert_eq!(reqs[1].messages.len(), 3, "user, assistant, user: {second}");
}

#[tokio::test]
async fn different_threads_still_run_concurrently() {
    let slow = Arc::new(SlowProvider::default());
    let p = Arc::new(
        Plat::with(Opts {
            limits: "run_timeout_secs = 30\nmax_concurrent_runs = 4".into(),
            provider: Some(slow.clone()),
            ..Opts::default()
        })
        .await,
    );
    p.bind("c", "alpha").await;
    p.bind("d", "beta").await;
    let a = {
        let p = p.clone();
        tokio::spawn(async move {
            p.asm
                .chat
                .handle_for(
                    agents_core::testing::TEST_TENANT_ID,
                    msg("c", "t1", "x", "u"),
                )
                .await
        })
    };
    let b = {
        let p = p.clone();
        tokio::spawn(async move {
            p.asm
                .chat
                .handle_for(
                    agents_core::testing::TEST_TENANT_ID,
                    msg("d", "t2", "y", "u"),
                )
                .await
        })
    };
    a.await.unwrap();
    b.await.unwrap();
    assert_eq!(slow.max_in_flight.load(Ordering::SeqCst), 2);
}
