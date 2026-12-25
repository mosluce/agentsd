//! Blind end-to-end acceptance of line-shared-oa at the agentsd level: the
//! platform is assembled exactly like `agentsd run` does
//! ([`agentsd::app::assemble`]) with a [`LineService`] started on the fake
//! LINE API. Everything is driven through the real signed webhook router:
//! claims with console-created codes, `@OA` runs answered by reply (or push
//! when LINE refuses the token), `/new`, buffered images downloaded through the
//! LINE content access, owner 1:1 links, schedules into LINE groups,
//! proposals made in LINE conversations and tenant isolation. Outcomes are
//! observed on the fake LINE API, the fake model and the store.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_agent_loop::testing::{FakeProvider, text_response, tool_use_response};
use agents_channel_line::testing::{
    FakeLineApi, FakeState, SentVia, json as j, sign, webhook_body,
};
use agents_channel_line::{LineService, LineServiceDeps};
use agents_core::config::{Config, LineConfig, LineSettings};
use agents_core::testing::TEST_TENANT_ID;
use agents_core::{AgentId, AgentSpec, TenantId, TenantRole};
use agents_model::{CreateOutcome, MessagesRequest, ModelProvider, ProviderKind};
use agents_scheduler::{ManualClock, NewScheduleRequest};
use agents_store::{DeliveryStatus, LineCodeKind, RunStatus, Store};
use agentsd::app::{Assembly, AssemblyDeps, assemble};
use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{TimeZone, Utc};
use common::{agent_toml, agents_toml, config_text, id, messages_json, start_line_consumer};
use tempfile::TempDir;
use tokio::sync::watch;
use tower::ServiceExt;

const SECRET: &str = "e2e-line-channel-secret";
const TOKEN: &str = "e2e-line-access-token-DO-NOT-LEAK";
const CONSOLE: &str = "https://agents.example.com";
const IMAGE_BYTES: &[u8] = b"\x89PNG-e2e-image-bytes";

/// A LINE group id (`C` + 32 hex digits).
fn group(n: u8) -> String {
    format!("C{:032x}", u128::from(n) + 0xe2e0)
}

/// A LINE user id (`U` + 32 hex digits).
fn user(n: u8) -> String {
    format!("U{:032x}", u128::from(n) + 0x5a50)
}

// ----- slow model -------------------------------------------------------------

/// The scripted fake model, optionally waiting before every answer.
#[derive(Clone)]
struct SlowProvider {
    inner: FakeProvider,
    delay: Arc<Mutex<Duration>>,
}

#[async_trait]
impl ModelProvider for SlowProvider {
    fn kind(&self) -> ProviderKind {
        self.inner.kind()
    }

    async fn create(&self, req: &MessagesRequest) -> CreateOutcome {
        let delay = *self.delay.lock().unwrap();
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        self.inner.create(req).await
    }
}

// ----- LINE content server ----------------------------------------------------

/// Serves LINE's `/v2/bot/message/{id}/content` on loopback, only with the
/// access token; records every message id requested.
async fn content_server() -> (String, Arc<Mutex<Vec<String>>>) {
    use axum::extract::Path;
    use axum::http::HeaderMap;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen2 = seen.clone();
    let app = axum::Router::new().route(
        "/v2/bot/message/{id}/content",
        axum::routing::get(move |Path(mid): Path<String>, headers: HeaderMap| {
            let seen = seen2.clone();
            async move {
                let ok = headers.get("authorization").and_then(|v| v.to_str().ok())
                    == Some(&format!("Bearer {TOKEN}"));
                if ok {
                    seen.lock().unwrap().push(mid);
                    (StatusCode::OK, IMAGE_BYTES.to_vec())
                } else {
                    (StatusCode::UNAUTHORIZED, Vec::new())
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), seen)
}

// ----- platform ---------------------------------------------------------------

struct E2e {
    _dir: TempDir,
    db_path: std::path::PathBuf,
    store: Store,
    provider: FakeProvider,
    delay: Arc<Mutex<Duration>>,
    api: Arc<FakeLineApi>,
    router: axum::Router,
    assembly: Assembly,
    content_seen: Arc<Mutex<Vec<String>>>,
    _stop: watch::Sender<bool>,
    _cancel: watch::Sender<bool>,
    /// The worker's queue consumer (webhook events are dispatched by it).
    _consumer: watch::Sender<bool>,
}

async fn e2e(reply_window_secs: u64) -> E2e {
    let dir = tempfile::tempdir().unwrap();
    let agents = format!("{}{}", agent_toml("agent-a", ""), agent_toml("agent-b", ""));
    let path = dir.path().join("agents.toml");
    std::fs::write(&path, config_text(dir.path(), "", &agents)).unwrap();
    let mut config = Config::load(&path).unwrap();
    config.tenants.default_max_concurrent_runs = config.limits.max_concurrent_runs as u32;
    let db_path = config.database_path();
    let store = Store::open(&db_path).await.unwrap();
    agents_toml::create(&store, &agents, &config.data_dir, config.limits.resources).await;
    // The test tenant's owner (link codes are owner-only).
    store
        .tenant(TEST_TENANT_ID)
        .add_member("owner-a", TenantRole::Owner)
        .await
        .unwrap();

    let mut state = FakeState::default();
    for n in 1..=20 {
        state.group_names.insert(group(n), format!("Group {n}"));
    }
    state.user_names.insert(user(1), "Owner On LINE".into());
    let api = Arc::new(FakeLineApi::with_state(state));
    let (data_base, content_seen) = content_server().await;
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
                    reply_window_secs,
                    replay_max_age_secs: 1800,
                    event_retention_days: 7,
                    history_runs: 10,
                },
            ),
            api: api.clone(),
            store: store.clone(),
            console_url: format!("{CONSOLE}/"),
            data_base,
        },
        stop_rx,
    )
    .await
    .expect("LINE service starts on the fake API");

    let provider = FakeProvider::new();
    let delay = Arc::new(Mutex::new(Duration::ZERO));
    let slow = SlowProvider {
        inner: provider.clone(),
        delay: delay.clone(),
    };
    let (cancel, cancel_rx) = watch::channel(false);
    let assembly = assemble(AssemblyDeps {
        store: store.clone(),
        resolver: agentsd::app::platform_resolver(Arc::new(slow)),
        sandbox: Arc::new(agents_core::testing_tool_sandbox::FakeToolSandbox::new()),
        gdrive_tools: None,
        drive: None,
        gcal_tools: None,
        github_tools: None,
        image_generation: None,
        calendar: None,
        bots: None,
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
    // The real public router with the LINE webhook mounted.
    let router =
        agentsd::app::with_line_webhook(agents_web::PublicRouter::new(), Some(&line)).into_router();
    // Let the service's start-up departure pass finish writing.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (consumer, _) = start_line_consumer(&store, &line);
    E2e {
        _dir: dir,
        db_path,
        store,
        provider,
        delay,
        api,
        router,
        assembly,
        content_seen,
        _stop: stop,
        _cancel: cancel,
        _consumer: consumer,
    }
}

static EVENT_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_id(prefix: &str) -> String {
    let n = EVENT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{prefix}{n:06}")
}

impl E2e {
    fn agent_in(&self, tenant: TenantId, slug: &str) -> AgentSpec {
        self.assembly.directory.by_slug(tenant, &id(slug)).unwrap()
    }

    /// Posts signed webhook events; LINE gets 200.
    async fn post(&self, events: &[serde_json::Value]) {
        let body = webhook_body(events);
        let req = Request::post(agents_channel_line::WEBHOOK_PATH)
            .header(
                agents_channel_line::webhook::SIGNATURE_HEADER,
                sign(SECRET.as_bytes(), &body),
            )
            .body(Body::from(body))
            .unwrap();
        let res = self.router.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    /// `@OA <rest>` from `sender` in `group_id`; returns the reply token.
    async fn mention(&self, group_id: &str, sender: &str, rest: &str) -> String {
        let rt = next_id("rt");
        self.post(&[self.mention_event(group_id, sender, rest, &rt)])
            .await;
        rt
    }

    fn mention_event(
        &self,
        group_id: &str,
        sender: &str,
        rest: &str,
        reply_token: &str,
    ) -> serde_json::Value {
        j::text(
            &next_id("E"),
            j::group_source(group_id, sender),
            &next_id(""),
            reply_token,
            &format!("@OA {rest}"),
            Some((0, 3)),
        )
    }

    /// A 1:1 text from `line_user`; returns the reply token.
    async fn direct(&self, line_user: &str, text: &str) -> String {
        let rt = next_id("rt");
        self.post(&[j::text(
            &next_id("E"),
            j::user_source(line_user),
            &next_id(""),
            &rt,
            text,
            None,
        )])
        .await;
        rt
    }

    /// Claims `group_id` for `tenant` with a console-created code posted in
    /// the group; returns the OA's answer.
    async fn claim(&self, tenant: TenantId, by: &str, group_id: &str) -> String {
        let code = self
            .store
            .tenant(tenant)
            .create_line_code(LineCodeKind::Group, by, Utc::now())
            .await
            .unwrap()
            .code;
        let before = self.sent().len();
        self.mention(group_id, &user(9), &code).await;
        let sent = self.wait_sent(before + 1).await;
        assert_eq!(sent[before].0, SentVia::Reply, "{sent:?}");
        assert!(
            self.store
                .tenant(tenant)
                .line_group_claim(group_id)
                .await
                .unwrap()
                .is_some(),
            "group not claimed; OA said {:?}",
            sent[before].1
        );
        sent[before].1.clone()
    }

    async fn bind(&self, tenant: TenantId, group_id: &str, slug: &str) {
        let key = self.agent_in(tenant, slug).key;
        self.store
            .tenant(tenant)
            .bind_channel(agents_channel_line::KIND, group_id, key, "admin")
            .await
            .unwrap();
    }

    fn sent(&self) -> Vec<(SentVia, String)> {
        self.api.sent_texts()
    }

    async fn wait_sent(&self, n: usize) -> Vec<(SentVia, String)> {
        for _ in 0..2000 {
            let sent = self.sent();
            if sent.len() >= n {
                return sent;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("expected {n} LINE messages, got {:?}", self.sent());
    }

    /// Waits until no more messages arrive for a short while.
    async fn settle(&self) {
        let mut last = self.sent().len();
        for _ in 0..10 {
            tokio::time::sleep(Duration::from_millis(30)).await;
            let now = self.sent().len();
            if now != last {
                last = now;
            }
        }
        self.assembly.chat.wait_idle().await;
    }

    /// `(tenant, agent_key, target_kind, reason)` of every push usage row.
    async fn push_rows(&self) -> Vec<(String, Option<String>, String, String)> {
        let pool =
            sqlx::SqlitePool::connect(&format!("sqlite://{}?mode=ro", self.db_path.display()))
                .await
                .unwrap();
        let rows = sqlx::query_as(
            "SELECT tenant_id, agent_key, target_kind, reason FROM line_push_usage ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        pool.close().await;
        rows
    }
}

fn system_text(req: &MessagesRequest) -> String {
    serde_json::to_string(&req.system).unwrap()
}

// ----- group chat ---------------------------------------------------------------

#[tokio::test]
async fn claimed_bound_group_mention_is_answered_by_free_reply_in_plain_text() {
    let p = e2e(50).await;
    let g = group(1);
    let claimed = p.claim(TEST_TENANT_ID, "owner-a", &g).await;
    assert!(
        claimed.contains("test"),
        "claim reply names the workspace: {claimed}"
    );
    p.bind(TEST_TENANT_ID, &g, "agent-a").await;
    p.provider.push_response(text_response(
        "**Hello** there\n\n| k | v |\n|---|---|\n| a | 1 |",
    ));
    p.api.clear_calls();

    let rt = p.mention(&g, &user(2), "hello").await;
    let sent = p.wait_sent(1).await;
    p.settle().await;
    let sent2 = p.sent();
    assert_eq!(sent2.len(), sent.len(), "exactly one answer: {sent2:?}");
    assert_eq!(sent[0].0, SentVia::Reply);
    assert!(
        p.api.calls().iter().any(|c| matches!(
            c,
            agents_channel_line::testing::Call::Reply { reply_token, .. } if *reply_token == rt
        )),
        "answered with the event's own reply token"
    );
    let text = &sent[0].1;
    assert!(text.contains("Hello there"), "{text}");
    assert!(
        !text.contains("**") && !text.contains("|---"),
        "plain text: {text}"
    );
    assert_eq!(p.api.push_count(), 0);
    assert!(p.push_rows().await.is_empty(), "no push usage for a reply");

    // The run saw the message, and LINE's format hint in its system prompt.
    let reqs = p.provider.requests();
    assert_eq!(reqs.len(), 1);
    assert!(messages_json(&reqs[0]).contains("hello"));
    let system = system_text(&reqs[0]);
    let hint = serde_json::to_string(agents_channel_line::FORMAT_HINT).unwrap();
    assert!(
        system.contains(hint.trim_matches('"')),
        "LINE format hint missing from system prompt: {system}"
    );
}

/// line-reply-first: a run finishing past the reply window still answers by
/// reply when LINE accepts the token; nothing is pushed or metered.
#[tokio::test]
async fn slow_run_still_replies_when_line_accepts_the_token() {
    let p = e2e(1).await;
    let g = group(2);
    p.claim(TEST_TENANT_ID, "owner-a", &g).await;
    p.bind(TEST_TENANT_ID, &g, "agent-b").await;
    p.api.clear_calls();
    *p.delay.lock().unwrap() = Duration::from_millis(2_200);
    p.provider.push_response(text_response("finally done"));

    p.mention(&g, &user(2), "take your time").await;
    let sent = p.wait_sent(1).await;
    p.settle().await;
    assert_eq!(p.sent().len(), 1, "delivered once: {:?}", p.sent());
    assert_eq!(sent[0].0, SentVia::Reply, "{sent:?}");
    assert!(sent[0].1.contains("finally done"));
    assert!(p.push_rows().await.is_empty());
}

/// A slow run whose token LINE refuses is pushed and metered as
/// `run_timeout`.
#[tokio::test]
async fn slow_run_with_a_refused_token_is_pushed_and_metered_as_run_timeout() {
    let p = e2e(1).await;
    let g = group(2);
    p.claim(TEST_TENANT_ID, "owner-a", &g).await;
    p.bind(TEST_TENANT_ID, &g, "agent-b").await;
    p.api.clear_calls();
    *p.delay.lock().unwrap() = Duration::from_millis(2_200);
    p.provider.push_response(text_response("finally done"));
    let rt = "rt-slow-refused";
    p.api
        .state
        .lock()
        .unwrap()
        .refused_reply_tokens
        .insert(rt.into());

    p.post(&[p.mention_event(&g, &user(2), "take your time", rt)])
        .await;
    let sent = p.wait_sent(1).await;
    p.settle().await;
    assert_eq!(p.sent().len(), 1, "delivered once: {:?}", p.sent());
    assert_eq!(sent[0].0, SentVia::Push(g.clone()), "{sent:?}");
    assert!(sent[0].1.contains("finally done"));

    let rows = p.push_rows().await;
    let key = p.agent_in(TEST_TENANT_ID, "agent-b").key.to_string();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].0, TEST_TENANT_ID.to_string());
    assert_eq!(rows[0].1.as_deref(), Some(key.as_str()), "{rows:?}");
    assert_eq!(rows[0].2, "group");
    assert_eq!(rows[0].3, "run_timeout");
}

#[tokio::test]
async fn unbound_group_points_to_the_console_line_page_without_running() {
    let p = e2e(50).await;
    let g = group(3);
    p.claim(TEST_TENANT_ID, "owner-a", &g).await;
    p.api.clear_calls();
    p.mention(&g, &user(2), "hello?").await;
    let sent = p.wait_sent(1).await;
    p.settle().await;
    assert_eq!(sent[0].0, SentVia::Reply);
    let text = &sent[0].1;
    assert!(
        text.contains(&format!("{CONSOLE}/console/w/{TEST_TENANT_ID}/line")),
        "{text}"
    );
    assert!(!text.contains("/agent bind"), "{text}");
    assert_eq!(p.provider.request_count(), 0, "no model call");
}

#[tokio::test]
async fn new_command_starts_the_next_run_with_empty_history() {
    let p = e2e(50).await;
    let g = group(4);
    p.claim(TEST_TENANT_ID, "owner-a", &g).await;
    p.bind(TEST_TENANT_ID, &g, "agent-a").await;
    p.api.clear_calls();
    for r in ["first", "second", "third"] {
        p.provider.push_response(text_response(r));
    }

    p.mention(&g, &user(2), "remember apples").await;
    p.wait_sent(1).await;
    p.mention(&g, &user(3), "what fruit").await;
    p.wait_sent(2).await;
    let reqs = p.provider.requests();
    assert!(
        messages_json(&reqs[1]).contains("remember apples"),
        "the group conversation continues"
    );

    p.mention(&g, &user(2), "/new").await;
    let sent = p.wait_sent(3).await;
    assert_eq!(sent[2].0, SentVia::Reply);
    assert!(sent[2].1.contains("新的對話"), "{}", sent[2].1);
    assert_eq!(p.provider.request_count(), 2, "/new runs nothing");

    p.mention(&g, &user(2), "and now").await;
    p.wait_sent(4).await;
    let reqs = p.provider.requests();
    assert_eq!(reqs.len(), 3);
    let third = messages_json(&reqs[2]);
    assert!(third.contains("and now"));
    assert!(!third.contains("remember apples"), "{third}");
    assert!(!third.contains("what fruit"), "{third}");
}

#[tokio::test]
async fn buffered_image_is_downloaded_into_the_workspace_inbox() {
    let p = e2e(50).await;
    let g = group(5);
    p.claim(TEST_TENANT_ID, "owner-a", &g).await;
    p.bind(TEST_TENANT_ID, &g, "agent-a").await;
    p.api.clear_calls();
    p.provider.push_response(text_response("a cat"));
    let image_mid = "770001";
    p.api
        .state
        .lock()
        .unwrap()
        .contents
        .insert(image_mid.into(), IMAGE_BYTES.to_vec());

    let sender = user(4);
    p.post(&[j::image(
        &next_id("E"),
        j::group_source(&g, &sender),
        image_mid,
        &next_id("rt"),
    )])
    .await;
    // An image without a mention runs nothing and sends nothing.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(p.provider.request_count(), 0);
    assert!(p.sent().is_empty(), "{:?}", p.sent());

    p.mention(&g, &sender, "what is this").await;
    p.wait_sent(1).await;
    p.settle().await;

    // Downloaded through the LINE content access (token-authenticated, the
    // loopback stand-in of LINE's data API).
    assert_eq!(
        p.content_seen.lock().unwrap().clone(),
        vec![image_mid.to_owned()]
    );
    let ws = p.agent_in(TEST_TENANT_ID, "agent-a").workspace_dir;
    let mut found = Vec::new();
    collect_files(&ws.join("inbox"), &mut found);
    assert!(
        found
            .iter()
            .any(|f| std::fs::read(f).unwrap() == IMAGE_BYTES),
        "inbox files: {found:?}"
    );
    let req = messages_json(&p.provider.requests()[0]);
    assert!(req.contains("/workspace/inbox/"), "{req}");
    assert!(!req.contains(TOKEN));
    assert!(!req.contains("line-content"), "{req}");
}

fn collect_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            collect_files(&p, out);
        } else {
            out.push(p);
        }
    }
}

// ----- owner 1:1 ----------------------------------------------------------------

#[tokio::test]
async fn bound_owner_direct_message_is_answered_by_the_default_agent() {
    let p = e2e(50).await;
    let agent_b = p.agent_in(TEST_TENANT_ID, "agent-b");
    p.store
        .tenant(TEST_TENANT_ID)
        .set_default_agent(Some(agent_b.key))
        .await
        .unwrap();
    // The owner's account has LINE bound (console-line-login): no code.
    let u = user(1);
    agents_store::testing::bind_line(&p.store, "owner-a", &u, "Owner LINE").await;

    p.provider.push_response(text_response("hi owner"));
    let rt = p.direct(&u, "what is on today").await;
    let sent = p.wait_sent(1).await;
    p.settle().await;
    assert_eq!(p.sent().len(), 1, "{:?}", p.sent());
    assert_eq!(sent[0].0, SentVia::Reply);
    assert!(sent[0].1.contains("hi owner"));
    assert!(p.api.calls().iter().any(|c| matches!(
        c,
        agents_channel_line::testing::Call::Reply { reply_token, .. } if *reply_token == rt
    )));
    let reqs = p.provider.requests();
    assert_eq!(reqs.len(), 1);
    assert!(messages_json(&reqs[0]).contains("what is on today"));
    assert!(
        system_text(&reqs[0]).contains("You are agent-b."),
        "the default agent ran: {}",
        system_text(&reqs[0])
    );
    assert_eq!(p.api.push_count(), 0);
}

// ----- schedules ----------------------------------------------------------------

#[tokio::test]
async fn schedule_into_a_line_group_is_pushed_and_skipped_after_release() {
    let p = e2e(50).await;
    let g = group(6);
    p.claim(TEST_TENANT_ID, "owner-a", &g).await;
    p.bind(TEST_TENANT_ID, &g, "agent-a").await;
    p.api.clear_calls();
    let service = p.assembly.scheduler.service(TEST_TENANT_ID);
    let sid = service
        .add(
            &id("agent-a"),
            NewScheduleRequest {
                channel_kind: agents_channel_line::KIND.into(),
                channel_key: g.clone(),
                cron: "0 9 * * *".into(),
                timezone: "Asia/Taipei".into(),
                prompt: "morning digest".into(),
                created_by: "admin".into(),
            },
        )
        .await
        .unwrap()
        .id;

    p.provider.push_response(text_response("digest body"));
    service.run_now(&id("agent-a"), sid).await.unwrap();
    p.assembly.scheduler.wait_idle().await;
    let sent = p.wait_sent(1).await;
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].0, SentVia::Push(g.clone()));
    assert!(
        sent[0].1.starts_with("Schedule "),
        "schedule marker: {}",
        sent[0].1
    );
    assert!(sent[0].1.contains("digest body"));
    let key = p.agent_in(TEST_TENANT_ID, "agent-a").key;
    let rows = p.push_rows().await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].1.as_deref(), Some(key.to_string().as_str()));
    assert_eq!(rows[0].3, "schedule");

    // Released: the next fire sends nothing and records a delivery failure.
    assert!(
        p.store
            .tenant(TEST_TENANT_ID)
            .release_line_group(&g)
            .await
            .unwrap()
    );
    let calls_before = p.provider.request_count();
    p.api.clear_calls();
    service.run_now(&id("agent-a"), sid).await.unwrap();
    p.assembly.scheduler.wait_idle().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        p.sent().is_empty(),
        "nothing sent to a released group: {:?}",
        p.sent()
    );
    assert_eq!(
        p.provider.request_count(),
        calls_before,
        "prompt not executed"
    );
    let runs = p
        .store
        .tenant(TEST_TENANT_ID)
        .list_runs(key, sid, 10)
        .await
        .unwrap();
    assert_eq!(runs.len(), 2, "{runs:?}");
    // started_at has one-second precision: tell the runs apart by outcome.
    let delivered = runs
        .iter()
        .filter(|r| {
            r.status == RunStatus::Succeeded && r.delivery == Some(DeliveryStatus::Delivered)
        })
        .count();
    let failed = runs
        .iter()
        .filter(|r| {
            matches!(r.delivery, Some(DeliveryStatus::Failed { .. }))
                || r.status == RunStatus::Failed
        })
        .count();
    assert_eq!((delivered, failed), (1, 1), "{runs:?}");
    assert_eq!(p.push_rows().await.len(), 1, "no new push usage");
}

// ----- proposals ----------------------------------------------------------------

#[tokio::test]
async fn schedule_proposal_in_a_line_group_gets_a_text_notice_with_console_link() {
    let p = e2e(50).await;
    let g = group(7);
    p.claim(TEST_TENANT_ID, "owner-a", &g).await;
    p.bind(TEST_TENANT_ID, &g, "agent-a").await;
    p.api.clear_calls();
    p.provider.push_response(tool_use_response(&[(
        "tu1",
        agentsd::schedule_tools::SCHEDULE_PROPOSE,
        serde_json::json!({
            "kind": "create",
            "cron": "0 9 * * *",
            "timezone": "Asia/Taipei",
            "prompt": "post the daily todo list",
        }),
    )]));
    p.provider.push_response(text_response("I proposed it."));

    p.mention(&g, &user(2), "every day at 9 post the todo list")
        .await;
    // The notice and the final answer.
    let sent = p.wait_sent(2).await;
    p.settle().await;
    let sent_all = p.sent();
    let notice = sent_all
        .iter()
        .find(|(_, t)| t.contains("/schedules#proposals") || t.contains("排程提案"))
        .unwrap_or_else(|| panic!("no proposal notice: {sent:?}"));
    assert!(
        notice
            .1
            .contains(&format!("{CONSOLE}/console/w/{TEST_TENANT_ID}/")),
        "console URL in notice: {}",
        notice.1
    );
    assert!(notice.1.contains("0 9 * * *"), "{}", notice.1);
    assert!(
        sent_all.iter().any(|(_, t)| t.contains("I proposed it.")),
        "{sent_all:?}"
    );
    // A notice is plain text (LINE messages carry no buttons) and no
    // Discord card was recorded for the proposal.
    let proposals = p
        .assembly
        .scheduler
        .service(TEST_TENANT_ID)
        .pending_proposals(Some(&id("agent-a")))
        .await
        .unwrap();
    assert_eq!(proposals.len(), 1, "{proposals:?}");
    assert!(proposals[0].card_message_id.is_none(), "{:?}", proposals[0]);
}

// ----- tenant isolation -----------------------------------------------------------

#[tokio::test]
async fn groups_of_two_tenants_with_the_same_slug_are_answered_by_their_own_agent() {
    let p = e2e(50).await;
    let b = p
        .store
        .operator()
        .create_tenant("Beta Works", "owner-b")
        .await
        .unwrap()
        .id;
    let def = |who: &str| agents_store::AgentDefinition {
        slug: AgentId::new("assistant").unwrap(),
        name: "assistant".into(),
        model: common::MODEL.into(),
        effort: Default::default(),
        network: Default::default(),
        instructions: format!("You are the assistant of {who}."),
        connectors: vec![],
        resources: None,
        disabled: false,
    };
    p.assembly
        .directory
        .create(TEST_TENANT_ID, def("TENANT-ALPHA"))
        .await
        .unwrap();
    p.assembly
        .directory
        .create(b, def("TENANT-BETA"))
        .await
        .unwrap();

    let g1 = group(8);
    let g2 = group(9);
    p.claim(TEST_TENANT_ID, "owner-a", &g1).await;
    let claimed_b = p.claim(b, "owner-b", &g2).await;
    assert!(claimed_b.contains("Beta Works"), "{claimed_b}");
    p.bind(TEST_TENANT_ID, &g1, "assistant").await;
    p.bind(b, &g2, "assistant").await;
    p.api.clear_calls();

    p.provider.push_response(text_response("answer one"));
    p.mention(&g1, &user(2), "question from g1").await;
    p.wait_sent(1).await;
    p.provider.push_response(text_response("answer two"));
    p.mention(&g2, &user(3), "question from g2").await;
    p.wait_sent(2).await;
    p.settle().await;

    let reqs = p.provider.requests();
    assert_eq!(reqs.len(), 2);
    for req in &reqs {
        let msgs = messages_json(req);
        let system = system_text(req);
        if msgs.contains("question from g1") {
            assert!(system.contains("TENANT-ALPHA"), "{system}");
            assert!(!system.contains("TENANT-BETA"));
            assert!(!msgs.contains("question from g2"));
        } else {
            assert!(msgs.contains("question from g2"), "{msgs}");
            assert!(system.contains("TENANT-BETA"), "{system}");
            assert!(!system.contains("TENANT-ALPHA"));
            assert!(!msgs.contains("question from g1"));
        }
    }
    // Each answer went back by reply, nothing was pushed.
    assert!(p.sent().iter().all(|(v, _)| *v == SentVia::Reply));
    // Claims are where they belong.
    assert!(
        p.store
            .tenant(b)
            .line_group_claim(&g1)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        p.store
            .tenant(TEST_TENANT_ID)
            .line_group_claim(&g2)
            .await
            .unwrap()
            .is_none()
    );
}
