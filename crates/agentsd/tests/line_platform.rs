//! line-shared-oa integration (tasks 3.2 route mount, 5.4, 6.2 hint, 6.5,
//! 7.1, 7.2, 8.4 CLI): the platform assembled with the LINE service on a
//! fake LINE API. Group messages arrive through the signed webhook, run the
//! bound agent and are answered through the tenant's LINE channel; `/new`
//! resets the group conversation; `line-content:` attachments are
//! downloaded with the token (never shown to the agent); LINE groups are
//! schedule destinations (a released group is not run); proposals made in
//! LINE get a text notice; skill changes need a linked member; tenant
//! deletion wakes the departure pass; the operator CLI lists push usage.

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use agents_agent_loop::testing::{FakeProvider, text_response};
use agents_channel_line::testing::{
    Call, FakeLineApi, FakeState, SentVia, json as j, sign, webhook_body,
};
use agents_channel_line::{LineService, LineServiceDeps};
use agents_core::channel::{
    Attachment, Author, ConversationRef, InboundMessage, InboundRoute, MessageRef, OutboundMessage,
    OutboundTarget, TenantChannels,
};
use agents_core::config::{Config, LineConfig, LineSettings};
use agents_core::testing::TEST_TENANT_ID;
use agents_core::{AgentSpec, TenantId};
use agents_scheduler::{
    Actor, DecisionSource, ManualClock, NewScheduleRequest, ScheduleChange, ScheduleDelivery,
    ScheduleDraftInput,
};
use agents_store::{
    LineCodeKind, LinePushReason, LineTargetKind, NewLinePush, ProposalOrigin, RunStatus, Store,
};
use agents_tenancy::TenantEvent;
use agents_web::PublicRouter;
use agentsd::app::{Assembly, AssemblyDeps, assemble, with_line_webhook};
use agentsd::platform::BotChannels;
use agentsd::schedule_tools::ProposalCards as _;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{TimeZone, Utc};
use common::*;
use tempfile::TempDir;
use tokio::sync::watch;
use tower::ServiceExt;

const SECRET: &str = "line-channel-secret";
const TOKEN: &str = "line-access-token-SECRET-123";
const CONSOLE: &str = "https://agents.example.com/";

/// A LINE group id as LINE issues them (`C` + 32 hex digits).
fn group(n: u8) -> String {
    format!("C{:032x}", u128::from(n) + 0xabc0)
}

struct LinePlatform {
    _dir: TempDir,
    store: Store,
    provider: FakeProvider,
    api: Arc<FakeLineApi>,
    line: Arc<LineService>,
    assembly: Assembly,
    _stop: watch::Sender<bool>,
    _cancel: watch::Sender<bool>,
    /// The worker's queue consumer (webhook events are dispatched by it).
    _consumer: watch::Sender<bool>,
}

async fn platform() -> LinePlatform {
    platform_with_data("https://data.invalid".into()).await
}

async fn platform_with_data(data_base: String) -> LinePlatform {
    let dir = tempfile::tempdir().unwrap();
    let agents = format!("{}{}", agent_toml("agent-a", ""), agent_toml("agent-b", ""));
    let path = dir.path().join("agents.toml");
    std::fs::write(&path, config_text(dir.path(), "", &agents)).unwrap();
    let mut config = Config::load(&path).unwrap();
    config.tenants.default_max_concurrent_runs = config.limits.max_concurrent_runs as u32;
    let store = Store::open(config.database_path()).await.unwrap();
    agents_toml::create(&store, &agents, &config.data_dir, config.limits.resources).await;

    let api = Arc::new(FakeLineApi::with_state(FakeState::default()));
    let (stop, stop_rx) = watch::channel(false);
    let line = LineService::start(
        LineServiceDeps {
            settings: LineSettings::new(
                SECRET,
                TOKEN,
                &LineConfig {
                    enabled: true,
                    max_groups: 50,
                    max_groups_per_tenant: 10,
                    reply_window_secs: 50,
                    replay_max_age_secs: 1800,
                    event_retention_days: 7,
                    history_runs: 10,
                },
            ),
            api: api.clone(),
            store: store.clone(),
            console_url: CONSOLE.into(),
            data_base,
        },
        stop_rx,
    )
    .await
    .unwrap();

    let provider = FakeProvider::new();
    let (cancel, cancel_rx) = watch::channel(false);
    let assembly = assemble(AssemblyDeps {
        store: store.clone(),
        resolver: agentsd::app::platform_resolver(Arc::new(provider.clone())),
        sandbox: Arc::new(agents_core::testing_tool_sandbox::FakeToolSandbox::new()),
        gdrive_tools: None,
        drive: None,
        gcal_tools: None,
        github_tools: None,
        image_generation: None,
        calendar: None,
        bots: None,
        // The production channels: BotChannels with LINE.
        channels: None,
        limits: config.limits.clone(),
        tenants: config.tenants.clone(),
        data_dir: config.data_dir.clone(),
        pricing: config.platform_pricing(),
        platform_model: None,
        cancel_runs: cancel_rx,
        clock: Arc::new(ManualClock::new(
            Utc.with_ymd_and_hms(2026, 11, 1, 8, 0, 0).unwrap(),
        )),
        http: reqwest::Client::new(),
        line: Some(line.clone()),
        context_editing: None,
        compaction: None,
    })
    .await
    .unwrap();
    assembly.set_console_url(CONSOLE);
    // The service's start-up departure pass writes in the background; the
    // store's read-then-write transactions (deferred `BEGIN`) can fail with
    // "database is locked" when they overlap it, so let it finish first.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (consumer, _) = start_line_consumer(&store, &line);
    LinePlatform {
        _dir: dir,
        store,
        provider,
        api,
        line,
        assembly,
        _stop: stop,
        _cancel: cancel,
        _consumer: consumer,
    }
}

impl LinePlatform {
    fn agent(&self, slug: &str) -> AgentSpec {
        self.assembly
            .directory
            .by_slug(TEST_TENANT_ID, &id(slug))
            .unwrap()
    }

    /// `group_id` claimed by `tenant`.
    async fn claim(&self, tenant: TenantId, group_id: &str, name: &str) {
        let code = self
            .store
            .tenant(tenant)
            .create_line_code(LineCodeKind::Group, "admin", Utc::now())
            .await
            .unwrap()
            .code;
        self.store
            .operator()
            .redeem_group_code(&code, group_id, name, 50, 10, Utc::now())
            .await
            .unwrap();
    }

    async fn bind(&self, group_id: &str, slug: &str) {
        let key = self.agent(slug).key;
        self.store
            .tenant(TEST_TENANT_ID)
            .bind_channel(agents_channel_line::KIND, group_id, key, "admin")
            .await
            .unwrap();
    }

    /// Posts signed webhook events.
    async fn webhook(&self, router: &axum::Router, events: &[serde_json::Value]) {
        let body = webhook_body(events);
        let req = Request::post(agents_channel_line::WEBHOOK_PATH)
            .header(
                agents_channel_line::webhook::SIGNATURE_HEADER,
                sign(SECRET.as_bytes(), &body),
            )
            .body(Body::from(body))
            .unwrap();
        let res = router.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    fn sent(&self) -> Vec<(SentVia, String)> {
        self.api.sent_texts()
    }

    async fn wait_sent(&self, n: usize) -> Vec<(SentVia, String)> {
        for _ in 0..1000 {
            let sent = self.sent();
            if sent.len() >= n {
                return sent;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("expected {n} LINE messages, got {:?}", self.sent());
    }
}

fn line_message(group_id: &str, message_id: &str, text: &str) -> InboundMessage {
    InboundMessage {
        conversation: ConversationRef {
            channel_kind: agents_channel_line::KIND.into(),
            channel_key: group_id.into(),
            conversation_key: group_id.into(),
        },
        route: InboundRoute::Bound,
        message_id: message_id.into(),
        source: MessageRef {
            channel_kind: agents_channel_line::KIND.into(),
            channel_key: group_id.into(),
            message_id: message_id.into(),
        },
        author: Author {
            id: "line:Uabc".into(),
            display_name: "Mos".into(),
        },
        text: text.into(),
        attachments: vec![],
    }
}

// ----- chat -------------------------------------------------------------------

#[tokio::test]
async fn group_mention_runs_the_bound_agent_and_replies_in_plain_text() {
    let p = platform().await;
    let g = group(1);
    p.claim(TEST_TENANT_ID, &g, "Family").await;
    p.bind(&g, "agent-a").await;
    p.provider.push_response(text_response(
        "**Hello** from `A`\n\n| a | b |\n|---|---|\n| 1 | 2 |",
    ));
    let router = p.line.webhook_router();
    p.webhook(
        &router,
        &[j::text(
            "E1",
            j::group_source(&g, "Uabc"),
            "1001",
            "rt1",
            "@OA hi there",
            Some((0, 3)),
        )],
    )
    .await;
    let sent = p.wait_sent(1).await;
    // Answered with the event's reply token (free), in plain text.
    assert_eq!(sent[0].0, SentVia::Reply);
    assert!(sent[0].1.contains("Hello from A"), "{}", sent[0].1);
    assert!(
        !sent[0].1.contains("**") && !sent[0].1.contains('`'),
        "{}",
        sent[0].1
    );

    let reqs = p.provider.requests();
    assert_eq!(reqs.len(), 1);
    assert!(messages_json(&reqs[0]).contains("hi there"));
    // The LINE format hint is in the system prompt, byte for byte.
    let system = serde_json::to_string(&reqs[0].system).unwrap();
    let hint = serde_json::to_string(agents_channel_line::FORMAT_HINT).unwrap();
    assert!(system.contains(hint.trim_matches('"')), "{system}");
    // No push, so no push usage.
    assert_eq!(p.api.push_count(), 0);
}

#[tokio::test]
async fn unbound_group_is_told_to_bind_an_agent_on_the_line_page() {
    let p = platform().await;
    let g = group(2);
    p.claim(TEST_TENANT_ID, &g, "Team").await;
    let router = p.line.webhook_router();
    p.webhook(
        &router,
        &[j::text(
            "E1",
            j::group_source(&g, "Uabc"),
            "1002",
            "rt2",
            "@OA hello",
            Some((0, 3)),
        )],
    )
    .await;
    let sent = p.wait_sent(1).await;
    assert_eq!(sent[0].0, SentVia::Reply);
    let text = &sent[0].1;
    assert!(
        text.contains("LINE group is not bound to an agent"),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "https://agents.example.com/console/w/{TEST_TENANT_ID}/line"
        )),
        "{text}"
    );
    assert!(!text.contains("/agent bind"), "{text}");
    // Never ran.
    assert!(p.provider.requests().is_empty());
}

#[tokio::test]
async fn discord_not_bound_text_is_unchanged() {
    // The shared-channel harness (Discord-like fake channel).
    let p = Platform::new().await;
    assert_eq!(
        p.say("nowhere", "t", "hi").await,
        agentsd::messages::NOT_BOUND
    );
}

#[tokio::test]
async fn group_new_starts_an_empty_conversation() {
    let p = platform().await;
    let g = group(3);
    p.claim(TEST_TENANT_ID, &g, "Family").await;
    p.bind(&g, "agent-a").await;
    p.provider.push_response(text_response("first answer"));
    p.provider.push_response(text_response("second answer"));
    p.provider.push_response(text_response("third answer"));
    let chat = &p.assembly.chat;
    chat.handle_for(TEST_TENANT_ID, line_message(&g, "2001", "remember apples"))
        .await;
    chat.handle_for(TEST_TENANT_ID, line_message(&g, "2002", "what fruit"))
        .await;
    let reqs = p.provider.requests();
    assert!(
        messages_json(&reqs[1]).contains("remember apples"),
        "continued"
    );

    // `@OA /new` reaches the handler as `reset_conversation`.
    use agents_core::channel::InboundHandler as _;
    p.assembly
        .chat
        .for_tenant(TEST_TENANT_ID)
        .reset_conversation(line_message(&g, "x", "").conversation)
        .await
        .unwrap();
    chat.handle_for(TEST_TENANT_ID, line_message(&g, "2003", "and now"))
        .await;
    let reqs = p.provider.requests();
    let third = messages_json(&reqs[2]);
    assert!(third.contains("and now"));
    assert!(!third.contains("remember apples"), "{third}");
    // Without a reply token every answer was pushed and recorded under the
    // agent.
    assert_eq!(p.api.push_count(), 3);
    let usage = p
        .store
        .tenant(TEST_TENANT_ID)
        .line_push_summary(
            Utc::now() - chrono::Duration::hours(1),
            Utc::now() + chrono::Duration::hours(1),
        )
        .await
        .unwrap();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].agent_key, Some(p.agent("agent-a").key));
    assert_eq!(usage[0].pushes, 3);
}

#[tokio::test]
async fn reset_of_an_unbound_group_needs_no_agent() {
    let p = platform().await;
    let g = group(4);
    p.claim(TEST_TENANT_ID, &g, "Family").await;
    p.assembly
        .chat
        .reset_conversation_for(TEST_TENANT_ID, line_message(&g, "x", "").conversation)
        .await
        .unwrap();
}

// ----- attachments ------------------------------------------------------------

/// Serves `/v2/bot/message/{id}/content` with `body`, only with the token.
async fn content_server(body: &'static [u8]) -> String {
    use axum::extract::Path;
    use axum::http::HeaderMap;
    let app = axum::Router::new().route(
        "/v2/bot/message/{id}/content",
        axum::routing::get(
            move |Path(_id): Path<String>, headers: HeaderMap| async move {
                let ok = headers.get("authorization").and_then(|v| v.to_str().ok())
                    == Some(&format!("Bearer {TOKEN}"));
                if ok {
                    (StatusCode::OK, body.to_vec())
                } else {
                    (StatusCode::UNAUTHORIZED, Vec::new())
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn line_attachments_are_downloaded_with_the_token_the_agent_never_sees() {
    let data = content_server(b"PNGDATA").await;
    let p = platform_with_data(data).await;
    let g = group(5);
    p.claim(TEST_TENANT_ID, &g, "Family").await;
    p.bind(&g, "agent-a").await;
    p.provider.push_response(text_response("nice photo"));
    let mut msg = line_message(&g, "3001", "what is this");
    msg.attachments = vec![Attachment {
        filename: "3000.jpg".into(),
        url: "line-content:3000".into(),
        size: 0,
    }];
    p.assembly.chat.handle_for(TEST_TENANT_ID, msg).await;

    let ws = p.agent("agent-a").workspace_dir;
    assert_eq!(
        std::fs::read(ws.join("inbox/3001/3000.jpg")).unwrap(),
        b"PNGDATA"
    );
    let text = messages_json(&p.provider.requests()[0]);
    assert!(text.contains("/workspace/inbox/3001/3000.jpg"), "{text}");
    assert!(!text.contains(TOKEN));
    assert!(!text.contains("line-content"), "{text}");
}

// ----- channels ---------------------------------------------------------------

#[tokio::test]
async fn bot_channels_offer_line_only_when_it_runs_and_scope_it_to_the_tenant() {
    let p = platform().await;
    let without = BotChannels::new(p.store.clone());
    assert!(!without.supports("line"));
    assert!(without.channel(TEST_TENANT_ID, "line").is_none());

    let with = BotChannels::new(p.store.clone()).with_line(Some(p.line.clone()));
    assert!(with.supports("line"));
    assert!(with.supports("discord"));
    assert!(!with.supports("slack"));

    // Tenant B's group.
    let b = p
        .store
        .operator()
        .create_tenant("Other", "owner-b")
        .await
        .unwrap()
        .id;
    let gb = group(6);
    p.claim(b, &gb, "B group").await;
    p.api.clear_calls();
    let a_channel = with.channel(TEST_TENANT_ID, "line").unwrap();
    let err = a_channel
        .send(
            OutboundTarget::Conversation(ConversationRef {
                channel_kind: "line".into(),
                channel_key: gb.clone(),
                conversation_key: gb.clone(),
            }),
            OutboundMessage {
                text: "leak".into(),
            },
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("not claimed"), "{err}");
    assert!(
        p.api
            .calls()
            .iter()
            .all(|c| !matches!(c, Call::Push { .. } | Call::Reply { .. })),
        "{:?}",
        p.api.calls()
    );
    // B's own channel reaches it.
    with.channel(b, "line")
        .unwrap()
        .send(
            OutboundTarget::Conversation(ConversationRef {
                channel_kind: "line".into(),
                channel_key: gb.clone(),
                conversation_key: gb.clone(),
            }),
            OutboundMessage { text: "ok".into() },
        )
        .await
        .unwrap();
    assert_eq!(p.api.push_count(), 1);
}

#[tokio::test]
async fn webhook_route_exists_only_with_line() {
    let p = platform().await;
    let post = || {
        Request::post(agents_channel_line::WEBHOOK_PATH)
            .header(agents_channel_line::webhook::SIGNATURE_HEADER, "bad")
            .body(Body::from("{\"events\":[]}"))
            .unwrap()
    };
    let off = with_line_webhook(PublicRouter::new(), None).into_router();
    assert_eq!(
        off.oneshot(post()).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    let on = with_line_webhook(PublicRouter::new(), Some(&p.line)).into_router();
    assert_eq!(
        on.oneshot(post()).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn console_sees_the_oa() {
    use agents_web::console::LineConsole as _;
    let p = platform().await;
    let console = agentsd::line::ConsoleLine(p.line.clone());
    assert_eq!(console.oa_name(), "oh my agent");
    assert!(
        console.add_friend_url().contains("ohmyagent"),
        "{}",
        console.add_friend_url()
    );
    assert_eq!(console.group_limits(), (50, 10));
    console.wake_departures();
}

// ----- schedules --------------------------------------------------------------

#[tokio::test]
async fn schedules_deliver_to_a_bound_line_group_and_skip_a_released_one() {
    let p = platform().await;
    let g = group(7);
    p.claim(TEST_TENANT_ID, &g, "Family").await;
    p.bind(&g, "agent-a").await;
    let service = p.assembly.scheduler.service(TEST_TENANT_ID);
    let sid = service
        .add(
            &id("agent-a"),
            NewScheduleRequest {
                channel_kind: "line".into(),
                channel_key: g.clone(),
                cron: "0 9 * * *".into(),
                timezone: "Asia/Taipei".into(),
                prompt: "daily report".into(),
                created_by: "admin".into(),
            },
        )
        .await
        .unwrap()
        .id;

    p.provider.push_response(text_response("report body"));
    service.run_now(&id("agent-a"), sid).await.unwrap();
    p.assembly.scheduler.wait_idle().await;
    let sent = p.sent();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].0, SentVia::Push(g.clone()));
    assert!(sent[0].1.starts_with("Schedule "), "{}", sent[0].1);
    assert!(sent[0].1.contains("report body"));
    let usage = p
        .store
        .tenant(TEST_TENANT_ID)
        .line_push_summary(
            Utc::now() - chrono::Duration::hours(1),
            Utc::now() + chrono::Duration::hours(1),
        )
        .await
        .unwrap();
    assert_eq!(usage[0].agent_key, Some(p.agent("agent-a").key));
    // The run's conversation is not the group's @OA conversation.
    p.provider.push_response(text_response("chat"));
    p.assembly
        .chat
        .handle_for(TEST_TENANT_ID, line_message(&g, "4001", "hello"))
        .await;
    let chat_req = messages_json(&p.provider.requests()[1]);
    assert!(!chat_req.contains("daily report"), "{chat_req}");

    // Released: the prompt is not run, the failure is recorded, the
    // schedule stays enabled.
    assert!(
        p.store
            .tenant(TEST_TENANT_ID)
            .release_line_group(&g)
            .await
            .unwrap()
    );
    let before = p.provider.requests().len();
    let pushes = p.api.push_count();
    service.run_now(&id("agent-a"), sid).await.unwrap();
    p.assembly.scheduler.wait_idle().await;
    assert_eq!(p.provider.requests().len(), before, "prompt not executed");
    assert_eq!(p.api.push_count(), pushes);
    let key = p.agent("agent-a").key;
    let runs = p
        .store
        .tenant(TEST_TENANT_ID)
        .list_runs(key, sid, 10)
        .await
        .unwrap();
    let failed: Vec<_> = runs
        .iter()
        .filter(|r| r.status == RunStatus::Failed)
        .collect();
    assert_eq!(failed.len(), 1, "{runs:?}");
    assert!(
        failed[0].detail.contains(agentsd::line::LINE_GROUP_GONE),
        "{}",
        failed[0].detail
    );
    let s = p
        .store
        .tenant(TEST_TENANT_ID)
        .schedule(key, sid)
        .await
        .unwrap()
        .unwrap();
    assert!(!s.paused);
}

#[tokio::test]
async fn line_schedules_are_refused_without_line() {
    // The shared-channel harness supports only the fake channel kind.
    let p = Platform::new().await;
    let err = p
        .assembly
        .scheduler
        .service(TEST_TENANT_ID)
        .add(
            &id("agent-a"),
            NewScheduleRequest {
                channel_kind: "line".into(),
                channel_key: group(8),
                cron: "0 9 * * *".into(),
                timezone: "UTC".into(),
                prompt: "x".into(),
                created_by: "admin".into(),
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, agents_scheduler::ScheduleError::UnsupportedChannel(_)),
        "{err:?}"
    );
}

// ----- proposals --------------------------------------------------------------

#[tokio::test]
async fn proposals_in_line_get_a_text_notice_and_the_decision() {
    let p = platform().await;
    let g = group(9);
    p.claim(TEST_TENANT_ID, &g, "Family").await;
    p.bind(&g, "agent-a").await;
    let service = p.assembly.scheduler.service(TEST_TENANT_ID);
    let long_prompt = format!("summarize the news {}", "x".repeat(400));
    let proposal = service
        .propose(
            &id("agent-a"),
            &Actor::Agent {
                run_id: "run-1".into(),
                requester: "line:Uabc".into(),
            },
            ScheduleChange::Create(ScheduleDraftInput {
                cron: "0 9 * * *".into(),
                timezone: "Asia/Taipei".into(),
                prompt: long_prompt.clone(),
                delivery: ScheduleDelivery::channel("line", g.clone()),
            }),
            ProposalOrigin {
                guild_id: None,
                channel_id: Some(g.clone()),
                thread_id: Some(g.clone()),
                channel_kind: None,
            },
        )
        .await
        .unwrap();
    let mut events = p.assembly.scheduler.proposal_events();
    p.assembly
        .proposal_cards
        .proposal_created(&p.agent("agent-a"), &proposal)
        .await;
    let sent = p.sent();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].0, SentVia::Push(g.clone()));
    let notice = &sent[0].1;
    assert!(notice.contains("排程提案"), "{notice}");
    assert!(
        notice.contains("0 9 * * *") && notice.contains("Asia/Taipei"),
        "{notice}"
    );
    assert!(notice.contains("Next run: "), "{notice}");
    assert!(
        notice.contains(&format!(
            "https://agents.example.com/console/w/{TEST_TENANT_ID}/agents/agent-a/schedules#proposals"
        )),
        "{notice}"
    );
    let excerpt: String = long_prompt.chars().take(200).collect();
    assert!(notice.contains(&excerpt));
    assert!(!notice.contains(&long_prompt.chars().take(201).collect::<String>()));
    // No card was stored.
    assert!(
        service
            .proposal(proposal.id)
            .await
            .unwrap()
            .card_message_id
            .is_none()
    );

    service
        .approve(proposal.id, "admin", DecisionSource::Console)
        .await
        .unwrap();
    let event = events.recv().await.unwrap();
    p.assembly.proposal_cards.on_event(&event).await;
    let sent = p.sent();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(sent[1].0, SentVia::Push(g.clone()));
    assert!(sent[1].1.contains("approved"), "{}", sent[1].1);
    // Both pushes were recorded under the agent.
    let usage = p
        .store
        .tenant(TEST_TENANT_ID)
        .line_push_summary(
            Utc::now() - chrono::Duration::hours(1),
            Utc::now() + chrono::Duration::hours(1),
        )
        .await
        .unwrap();
    assert_eq!(usage[0].pushes, 2);
    assert_eq!(usage[0].agent_key, Some(p.agent("agent-a").key));
}

/// skill-direct-apply 2.1 / 2.2 / 2.5: in a LINE group, a member who has
/// not linked an account cannot change skills; once their LINE account is
/// linked to an owner, the change applies at once, is recorded under the
/// owner's Discord id with the group and the start of the message, the
/// other owner gets a LINE push before the agent's answer in the group.
#[tokio::test]
async fn skill_changes_in_a_line_group_need_a_linked_member() {
    let p = platform().await;
    let g = group(12);
    p.claim(TEST_TENANT_ID, &g, "Family").await;
    p.bind(&g, "agent-a").await;
    let write = || {
        agents_agent_loop::testing::tool_use_response(&[(
            "tu1",
            agentsd::skill_tools::SKILL_WRITE,
            serde_json::json!({
                "action": "create",
                "name": "口語對照表",
                "description": "When a customer orders with shorthand",
                "body": "「老樣子」= A 款 10 箱"
            }),
        )])
    };
    let tenant = p.store.tenant(TEST_TENANT_ID);
    let agent = p.agent("agent-a").key;

    // Unlinked: refused.
    p.provider.push_response(write());
    p.provider
        .push_response(text_response("只有 owner 或 admin 能修改技能。"));
    p.assembly
        .chat
        .handle_for(
            TEST_TENANT_ID,
            line_message(&g, "m1", "記住：說「老樣子」就是指 A 款 10 箱"),
        )
        .await;
    let sent = p.wait_sent(1).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].0, SentVia::Push(g.clone()));
    assert!(tenant.skill_index(agent).await.unwrap().is_empty());

    // Linked to an owner; a second owner has a linked LINE account too.
    tenant
        .add_member("owner-1", agents_core::TenantRole::Owner)
        .await
        .unwrap();
    tenant
        .add_member("owner-2", agents_core::TenantRole::Owner)
        .await
        .unwrap();
    for (member, line_user) in [("owner-1", "Uabc"), ("owner-2", "Uother")] {
        agents_store::testing::bind_line(&p.store, member, line_user, "LINE name").await;
    }
    p.provider.push_response(write());
    p.provider.push_response(text_response("記住了。"));
    p.assembly
        .chat
        .handle_for(
            TEST_TENANT_ID,
            line_message(&g, "m2", "記住：說「老樣子」就是指 A 款 10 箱"),
        )
        .await;
    let sent = p.wait_sent(3).await;
    assert_eq!(tenant.skill_index(agent).await.unwrap().len(), 1);
    let page = tenant
        .agent_skill_revisions(agent, &agents_store::SkillRevisionFilter::default())
        .await
        .unwrap();
    let r = &page.revisions[0];
    assert_eq!(r.actor_id, "owner-1");
    assert_eq!(r.actor_name.as_deref(), Some("Mos"));
    assert_eq!(r.actor_role, Some(agents_core::TenantRole::Owner));
    let o = r.chat.as_ref().unwrap();
    assert_eq!(o.channel_kind, "line");
    assert_eq!(o.channel_id.as_deref(), Some(g.as_str()));
    assert_eq!(o.thread_id.as_deref(), Some(g.as_str()));
    assert_eq!(
        o.source_excerpt.as_deref(),
        Some("記住：說「老樣子」就是指 A 款 10 箱")
    );

    // The other owner's push (not the actor's), then the answer in the
    // group (pushed: this message came without a reply token).
    assert_eq!(sent.len(), 3, "{sent:?}");
    assert_eq!(sent[1].0, SentVia::Push("Uother".into()), "{sent:?}");
    assert!(sent[1].1.contains("口語對照表"), "{}", sent[1].1);
    assert!(sent[1].1.contains("LINE group \"Family\""), "{}", sent[1].1);
    assert!(
        sent[1].1.contains(&format!(
            "https://agents.example.com/console/w/{TEST_TENANT_ID}/agents/agent-a/skills/{}/history?to={}",
            r.skill_id, r.id
        )),
        "{}",
        sent[1].1
    );
    assert_eq!(sent[2].0, SentVia::Push(g.clone()), "{sent:?}");
    assert!(sent[2].1.contains("記住了"), "{sent:?}");
}

// ----- tenant deletion --------------------------------------------------------

#[tokio::test]
async fn tenant_deletion_wakes_the_departure_pass() {
    let p = platform().await;
    let b = p
        .store
        .operator()
        .create_tenant("Gone", "owner-b")
        .await
        .unwrap()
        .id;
    let gb = group(10);
    p.claim(b, &gb, "B group").await;
    // Let the start-up pass finish first.
    tokio::time::sleep(Duration::from_millis(50)).await;
    p.store.operator().mark_deleting(b).await.unwrap();
    p.store.tenant(b).delete_tenant().await.unwrap();
    p.assembly
        .events
        .dispatch(TenantEvent::Deleted { tenant_id: b })
        .await;
    for _ in 0..400 {
        if p.api.calls().contains(&Call::LeaveGroup(gb.clone())) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!(
        "the OA did not leave the deleted tenant's group: {:?}",
        p.api.calls()
    );
}

// ----- operator CLI -----------------------------------------------------------

#[tokio::test]
async fn cli_lists_line_push_usage_per_tenant_and_agent() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agents.toml");
    std::fs::write(&path, "data_dir = \"data\"\n").unwrap();
    std::fs::create_dir_all(dir.path().join("data")).unwrap();
    let store = Store::open(dir.path().join("data").join("agents.db"))
        .await
        .unwrap();
    let a = store
        .operator()
        .create_tenant("Acme", "owner-a")
        .await
        .unwrap()
        .id;
    let b = store
        .operator()
        .create_tenant("Beta\u{1b}[31m", "owner-b")
        .await
        .unwrap()
        .id;
    let rec = store
        .tenant(a)
        .create_agent(agents_store::AgentDefinition {
            slug: id("helper"),
            name: "Helper".into(),
            model: MODEL.into(),
            effort: Default::default(),
            network: Default::default(),
            instructions: "x".into(),
            connectors: vec![],
            resources: None,
            disabled: false,
        })
        .await
        .unwrap();
    let nov: chrono::DateTime<Utc> = "2026-11-05T10:00:00Z".parse().unwrap();
    let push = |agent, objects, members, at| NewLinePush {
        agent_key: agent,
        target_kind: LineTargetKind::Group,
        reason: LinePushReason::Schedule,
        message_objects: objects,
        group_members: members,
        at,
    };
    let ta = store.tenant(a);
    ta.record_line_push(&push(Some(rec.key), 2, Some(10), nov))
        .await
        .unwrap();
    ta.record_line_push(&push(Some(rec.key), 1, Some(10), nov))
        .await
        .unwrap();
    ta.record_line_push(&push(None, 1, None, nov))
        .await
        .unwrap();
    store
        .tenant(b)
        .record_line_push(&push(None, 3, Some(4), nov))
        .await
        .unwrap();
    // Another month: not counted.
    ta.record_line_push(&push(
        Some(rec.key),
        5,
        Some(10),
        "2026-10-31T23:59:00Z".parse().unwrap(),
    ))
    .await
    .unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_agentsd"))
        .arg("--config")
        .arg(&path)
        .args(["admin", "line-push", "--month", "2026-11"])
        .env_remove("AGENTS_CONFIG")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        out.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains("LINE push usage, 2026-11 (UTC)"), "{text}");
    let row_a = text
        .lines()
        .find(|l| l.starts_with(&a.to_string()) && l.contains("helper"))
        .unwrap_or_else(|| panic!("{text}"));
    // 2 pushes, 3 messages, 30 estimated recipients.
    let cols: Vec<&str> = row_a.split_whitespace().collect();
    assert_eq!(&cols[1..5], ["helper", "2", "3", "30"], "{row_a}");
    assert!(row_a.ends_with("Acme"));
    let row_a_system = text
        .lines()
        .find(|l| l.starts_with(&a.to_string()) && !l.contains("helper"))
        .unwrap();
    assert_eq!(
        &row_a_system.split_whitespace().collect::<Vec<_>>()[1..5],
        ["-", "1", "1", "1"]
    );
    let row_b = text
        .lines()
        .find(|l| l.starts_with(&b.to_string()))
        .unwrap();
    assert_eq!(
        &row_b.split_whitespace().collect::<Vec<_>>()[1..5],
        ["-", "1", "3", "12"]
    );
    // Tenant names cannot inject terminal escapes.
    assert!(!text.contains('\u{1b}'));
    assert!(
        text.contains("total: pushes 4, messages 7, estimated recipients 43"),
        "{text}"
    );

    // An empty month and a bad month.
    let out = Command::new(env!("CARGO_BIN_EXE_agentsd"))
        .arg("--config")
        .arg(&path)
        .args(["admin", "line-push", "--month", "2025-01"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("no LINE push usage in 2025-01"));
    let out = Command::new(env!("CARGO_BIN_EXE_agentsd"))
        .arg("--config")
        .arg(&path)
        .args(["admin", "line-push", "--month", "11-2026"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("expected YYYY-MM"));
}
