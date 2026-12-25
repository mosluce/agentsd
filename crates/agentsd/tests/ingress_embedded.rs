//! inbound-ingress-split 7.1 and 6.6: the worker as `agentsd run` wires it
//! in embedded mode. Events reach the agents only through `inbound_events`:
//! a Discord message saved by the ingress' queue sink ([`InboundQueue`],
//! as the gateway connection saves it) and a signed LINE webhook posted to
//! the main router are claimed by the [`InboundConsumer`] and dispatched
//! ([`DiscordDispatch`], the LINE service), and the agents' replies go out
//! through the fakes. The Discord gateway itself cannot be faked here, so
//! the test starts at the queue.
//!
//! At shutdown the consumer stops first ([`agentsd::app::stop_intake`]):
//! events saved afterwards stay pending and nothing is sent for them.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_agent_loop::testing::{FakeProvider, text_response};
use agents_channel_discord::inbound::{DiscordMessageV1, PlacementV1};
use agents_channel_discord::{
    ChannelPlacement, ConnectionApis, DiscordApi, DiscordDispatch, InboundQueue, InboundSink,
    TenantDiscordChannel, WebhookReplies,
};
use agents_channel_line::testing::{
    FakeLineApi, FakeState, SentVia, json as j, sign, webhook_body,
};
use agents_channel_line::{LineService, LineServiceDeps};
use agents_core::TenantId;
use agents_core::channel::{ChannelAdapter, ChannelError, TenantChannels};
use agents_core::config::{Config, LineConfig, LineSettings};
use agents_core::testing::TEST_TENANT_ID;
use agents_scheduler::ManualClock;
use agents_store::{LineCodeKind, Store};
use agentsd::app::{
    Assembly, AssemblyDeps, assemble, inbound_dispatchers, stop_intake, with_line_webhook_waking,
};
use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{TimeZone, Utc};
use common::*;
use tempfile::TempDir;
use tokio::sync::{Notify, watch};
use tower::ServiceExt;

const SECRET: &str = "line-channel-secret";
const TOKEN: &str = "line-access-token-SECRET-123";
const CONSOLE: &str = "https://agents.example.com/";
const GUILD: &str = "300000000000000001";
const CHANNEL: &str = "300000000000000002";
const BOT_USER: &str = "300000000000000003";
const THREAD: &str = "300000000000000009";

/// A LINE group id as LINE issues them (`C` + 32 hex digits).
fn group(n: u8) -> String {
    format!("C{:032x}", u128::from(n) + 0xabc0)
}

/// A Discord snowflake made now (so the event is recent).
fn snowflake(n: u64) -> String {
    let ms = u64::try_from(Utc::now().timestamp_millis()).unwrap() - 1_420_070_400_000;
    ((ms << 22) + n).to_string()
}

// ----- fakes -------------------------------------------------------------

/// Records the bot's REST calls as `"<op> <channel> …"`.
#[derive(Default)]
struct Discord {
    log: Mutex<Vec<String>>,
}

impl Discord {
    fn push(&self, s: String) {
        self.log.lock().unwrap().push(s);
    }

    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

#[async_trait]
impl DiscordApi for Discord {
    async fn placement(&self, _: &str) -> Result<ChannelPlacement, ChannelError> {
        Ok(ChannelPlacement::Main)
    }
    async fn create_thread_from_message(
        &self,
        channel: &str,
        message: &str,
        _: &str,
    ) -> Result<String, ChannelError> {
        self.push(format!("thread {channel} {message}"));
        Ok(THREAD.into())
    }
    async fn create_thread(&self, channel: &str, _: &str) -> Result<String, ChannelError> {
        self.push(format!("thread {channel}"));
        Ok(THREAD.into())
    }
    async fn send_message(&self, channel: &str, text: &str) -> Result<(), ChannelError> {
        self.push(format!("send {channel} {text}"));
        Ok(())
    }
    async fn reply(&self, channel: &str, message: &str, text: &str) -> Result<(), ChannelError> {
        self.push(format!("reply {channel} {message} {text}"));
        Ok(())
    }
    async fn broadcast_typing(&self, _: &str) -> Result<(), ChannelError> {
        Ok(())
    }
}

/// The tenant's own bot client, as `DiscordApis` hands it out.
struct Apis(Arc<Discord>);

#[async_trait]
impl ConnectionApis for Apis {
    async fn own_api(&self, _: TenantId) -> Option<Arc<dyn DiscordApi>> {
        Some(self.0.clone())
    }
    fn shared_bot_api(&self) -> Option<Arc<dyn DiscordApi>> {
        None
    }
}

/// Outbound channels: Discord through the fake bot, LINE through the
/// service (as `BotChannels` does).
struct Channels {
    discord: Arc<Discord>,
    line: Arc<LineService>,
}

impl TenantChannels for Channels {
    fn channel(&self, tenant: TenantId, kind: &str) -> Option<Arc<dyn ChannelAdapter>> {
        match kind {
            agents_channel_discord::KIND => {
                Some(Arc::new(TenantDiscordChannel::new(self.discord.clone())))
            }
            agents_channel_line::KIND => Some(self.line.channel(tenant)),
            _ => None,
        }
    }

    fn supports(&self, kind: &str) -> bool {
        kind == agents_channel_discord::KIND || kind == agents_channel_line::KIND
    }
}

// ----- platform ----------------------------------------------------------

struct Worker {
    _dir: TempDir,
    store: Store,
    provider: FakeProvider,
    discord: Arc<Discord>,
    line_api: Arc<FakeLineApi>,
    assembly: Assembly,
    /// The main router with the LINE webhook (embedded mode).
    router: axum::Router,
    /// The ingress' Discord sink, waking the consumer.
    queue: InboundQueue,
    stop_consumer: watch::Sender<bool>,
    consumer: Option<tokio::task::JoinHandle<()>>,
    _stop_line: watch::Sender<bool>,
    _cancel: watch::Sender<bool>,
}

async fn worker() -> Worker {
    let dir = tempfile::tempdir().unwrap();
    let agents = agent_toml("agent-a", "");
    let path = dir.path().join("agents.toml");
    std::fs::write(&path, config_text(dir.path(), "", &agents)).unwrap();
    let mut config = Config::load(&path).unwrap();
    config.tenants.default_max_concurrent_runs = config.limits.max_concurrent_runs as u32;
    let store = Store::open(config.database_path()).await.unwrap();
    agents_toml::create(&store, &agents, &config.data_dir, config.limits.resources).await;

    let line_api = Arc::new(FakeLineApi::with_state(FakeState::default()));
    let (stop_line, stop_line_rx) = watch::channel(false);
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
            api: line_api.clone(),
            store: store.clone(),
            console_url: CONSOLE.into(),
            data_base: "https://data.invalid".into(),
        },
        stop_line_rx,
    )
    .await
    .unwrap();

    let discord = Arc::new(Discord::default());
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
        // As in `agentsd run`: no supervisor wired to the chat path.
        bots: None,
        channels: Some(Arc::new(Channels {
            discord: discord.clone(),
            line: line.clone(),
        })),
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

    // The worker side, wired like `agentsd run` in embedded mode.
    let discord_dispatch = Arc::new(DiscordDispatch::new(
        assembly.services.clone(),
        Arc::new(Apis(discord.clone())),
        Arc::new(WebhookReplies::new().with_api_base("http://127.0.0.1:1")),
        Duration::from_secs(config.interaction_replay_max_age_secs()),
    ));
    let wake = Arc::new(Notify::new());
    let router = with_line_webhook_waking(
        agents_web::PublicRouter::new(),
        Some(&line),
        Some(wake.clone()),
    )
    .into_router();
    let queue = InboundQueue::new(store.clone(), Some(wake.clone()));
    // The service's start-up departure pass writes in the background; let
    // it finish first.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (stop_consumer, consumer) = start_consumer(
        &store,
        inbound_dispatchers(discord_dispatch, Some(&line)),
        Some(wake),
    );
    Worker {
        _dir: dir,
        store,
        provider,
        discord,
        line_api,
        assembly,
        router,
        queue,
        stop_consumer,
        consumer: Some(consumer),
        _stop_line: stop_line,
        _cancel: cancel,
    }
}

impl Worker {
    /// Lets the test tenant's bot serve [`GUILD`] and binds [`CHANNEL`] to
    /// `agent-a`.
    async fn bind_discord(&self) {
        let ts = self.store.tenant(TEST_TENANT_ID);
        ts.allow_guild(GUILD).await.unwrap();
        let key = self
            .assembly
            .directory
            .by_slug(TEST_TENANT_ID, &id("agent-a"))
            .unwrap()
            .key;
        ts.bind_channel(agents_channel_discord::KIND, CHANNEL, key, "admin")
            .await
            .unwrap();
    }

    /// `group_id` claimed by the test tenant and bound to `agent-a`.
    async fn bind_line(&self, group_id: &str) {
        let code = self
            .store
            .tenant(TEST_TENANT_ID)
            .create_line_code(LineCodeKind::Group, "admin", Utc::now())
            .await
            .unwrap()
            .code;
        self.store
            .operator()
            .redeem_group_code(&code, group_id, "Family", 50, 10, Utc::now())
            .await
            .unwrap();
        let key = self
            .assembly
            .directory
            .by_slug(TEST_TENANT_ID, &id("agent-a"))
            .unwrap()
            .key;
        self.store
            .tenant(TEST_TENANT_ID)
            .bind_channel(agents_channel_line::KIND, group_id, key, "admin")
            .await
            .unwrap();
    }

    /// A mention of the bot in [`CHANNEL`], saved as the ingress saves it.
    async fn discord_mention(&self, message_id: &str, text: &str) {
        let msg = DiscordMessageV1 {
            guild_id: Some(GUILD.into()),
            channel_id: CHANNEL.into(),
            message_id: message_id.into(),
            author_id: "300000000000000004".into(),
            author_display_name: "Mos".into(),
            author_is_bot: false,
            bot_user_id: BOT_USER.into(),
            mentions_bot: true,
            text: text.into(),
            attachments: vec![],
            placement: PlacementV1::Main,
        };
        let connection = agents_store::own_connection(TEST_TENANT_ID);
        assert!(self.queue.save(msg.to_inbound(&connection)).await.unwrap());
    }

    /// Posts a signed LINE webhook to the main router.
    async fn line_mention(&self, group_id: &str, event_id: &str, text: &str) {
        let body = webhook_body(&[j::text(
            event_id,
            j::group_source(group_id, "Uabc"),
            &format!("{event_id}-m"),
            &format!("{event_id}-rt"),
            &format!("@OA {text}"),
            Some((0, 3)),
        )]);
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

    async fn wait_for(&self, what: &str, done: impl Fn() -> bool) {
        for _ in 0..1000 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("timed out waiting for {what}");
    }

    async fn stop_intake(&mut self) {
        let consumer = self.consumer.take().unwrap();
        stop_intake(&self.stop_consumer, consumer, &self.assembly.chat).await;
    }

    /// The pending events now in the queue (claimed by a test worker).
    async fn pending_ids(&self) -> Vec<String> {
        let mut ids = Vec::new();
        while let Some(e) = self
            .store
            .inbound_events()
            .claim_next("inspector", chrono::Duration::minutes(5), Utc::now())
            .await
            .unwrap()
        {
            ids.push(e.id);
        }
        ids.sort();
        ids
    }
}

/// 7.1: a Discord message and a LINE webhook both go through
/// `inbound_events` and get the agent's reply.
#[tokio::test]
async fn embedded_worker_answers_discord_and_line_through_the_queue() {
    let w = worker().await;
    w.bind_discord().await;
    let g = group(1);
    w.bind_line(&g).await;
    w.provider
        .push_response(text_response("hello from discord"));
    w.provider.push_response(text_response("hello from line"));

    let message_id = snowflake(1);
    w.discord_mention(&message_id, "hi from discord").await;
    w.wait_for("the Discord reply", || {
        w.discord
            .log()
            .iter()
            .any(|l| l.contains("hello from discord"))
    })
    .await;
    let log = w.discord.log();
    // A thread from the message, the answer in it.
    assert_eq!(log[0], format!("thread {CHANNEL} {message_id}"), "{log:?}");
    assert!(
        log.iter()
            .any(|l| l.starts_with(&format!("send {THREAD} ")) && l.contains("hello from discord")),
        "{log:?}"
    );

    w.line_mention(&g, "E1", "hi from line").await;
    w.wait_for("the LINE reply", || !w.line_api.sent_texts().is_empty())
        .await;
    let sent = w.line_api.sent_texts();
    assert_eq!(sent[0].0, SentVia::Reply);
    assert!(sent[0].1.contains("hello from line"), "{sent:?}");

    let reqs = w.provider.requests();
    assert_eq!(reqs.len(), 2);
    assert!(messages_json(&reqs[0]).contains("hi from discord"));
    assert!(messages_json(&reqs[1]).contains("hi from line"));
    // Both events were finished; nothing is left in the queue.
    assert!(w.pending_ids().await.is_empty());
}

/// 6.6: after the intake stops, newly saved events stay pending and
/// nothing is sent for them (no "shutting down" reply either).
#[tokio::test]
async fn events_saved_after_the_intake_stops_stay_pending_without_outbound_calls() {
    let mut w = worker().await;
    w.bind_discord().await;
    let g = group(2);
    w.bind_line(&g).await;
    w.stop_intake().await;

    let message_id = snowflake(2);
    w.discord_mention(&message_id, "too late").await;
    w.line_mention(&g, "E2", "too late").await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    assert!(w.discord.log().is_empty(), "{:?}", w.discord.log());
    assert!(w.line_api.sent_texts().is_empty());
    assert!(w.provider.requests().is_empty());
    assert_eq!(
        w.pending_ids().await,
        vec![format!("discord:msg:{message_id}"), "line:E2".to_owned()]
    );
}
