//! inbound-ingress-split blind acceptance (rounds 1 and 2) for tasks 5.3,
//! 5.4, 6.6 and 7.1, written against the specs (inbound-ingress,
//! discord-channel, line-channel) and design D1/D5/D10/D11 only.
//!
//! Process tests drive the real `agentsd ingress` binary:
//! - a signed LINE webhook is saved before the 200, a bad signature is a
//!   401, SIGTERM ends the process cleanly within 15 seconds;
//! - against an unmigrated database the ingress waits (it never migrates)
//!   and proceeds once the worker migrated it (D10);
//! - a public `[ingress] listen` without `allow_public_listen` is refused.
//!
//! In-process tests assemble the worker the way the existing embedded tests
//! do (`assemble` + `inbound_dispatchers` + `with_line_webhook_waking` +
//! `InboundConsumer`): `agentsd run` itself has no public seam that accepts
//! fakes. Events saved while the consumer is stopped are processed after it
//! starts, in order per chat, exactly once.
//!
//! Round 2 adds: a save that fails is never acknowledged (500, not 200);
//! a message not addressed to the bot is saved and then dropped without a
//! reply and without keeping its content; an event older than the replay
//! age is skipped; a busy chat does not hold up another chat.

mod common;

use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agents_agent_loop::testing::{FakeProvider, text_response};
use agents_channel_discord::inbound::{DiscordMessageV1, PlacementV1};
use agents_channel_discord::{
    ChannelPlacement, ConnectionApis, DiscordApi, DiscordDispatch, InboundQueue, InboundSink,
    TenantDiscordChannel, WebhookReplies,
};
use agents_channel_line::testing::{FakeLineApi, FakeState, json as j, sign, webhook_body};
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

// ======================================================================
// The `agentsd ingress` process
// ======================================================================

const MASTER_KEY: &str = "QUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUE=";
const P_LINE_SECRET: &str = "blind-ingress-line-secret-7zz";
const P_LINE_TOKEN: &str = "blind-ingress-line-token-SECRET-42";

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn ingress_config(data: &Path, listen: &str) -> String {
    format!(
        r#"
data_dir = "{}"
public_url = "https://agents.example.com"
[runtime_image]
image = "agents-tools:dev"
[model_provider]
kind = "anthropic"
model = "claude-opus-5-5"
[model_provider.price]
input_per_mtok_micros = 4000000
output_per_mtok_micros = 20000000
cache_write_per_mtok_micros = 5000000
cache_read_per_mtok_micros = 200000
[line]
enabled = true
[ingress]
mode = "external"
listen = "{listen}"
"#,
        data.display()
    )
}

fn ingress_cmd(config: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentsd"));
    cmd.arg("--config").arg(config).arg("ingress");
    for k in [
        "AGENTS_CONFIG",
        "DISCORD_BOT_TOKEN",
        "ANTHROPIC_API_KEY",
        "AWS_BEARER_TOKEN_BEDROCK",
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_PROFILE",
        "GOOGLE_CLIENT_SECRET",
        "DISCORD_CLIENT_SECRET",
    ] {
        cmd.env_remove(k);
    }
    cmd.env("AGENTS_MASTER_KEY", MASTER_KEY)
        .env("LINE_CHANNEL_SECRET", P_LINE_SECRET)
        .env("LINE_CHANNEL_ACCESS_TOKEN", P_LINE_TOKEN)
        .env("DOCKER_HOST", "unix:///nonexistent/docker.sock")
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "info")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

/// Collects the child's stdout and stderr in the background, so a test can
/// look at the log while the process still runs.
struct Running {
    child: Child,
    log: Arc<Mutex<String>>,
    readers: Vec<std::thread::JoinHandle<()>>,
}

impl Running {
    fn spawn(mut cmd: Command) -> Self {
        let mut child = cmd.spawn().unwrap();
        let log = Arc::new(Mutex::new(String::new()));
        let mut readers = Vec::new();
        let out: Box<dyn std::io::Read + Send> = Box::new(child.stdout.take().unwrap());
        let err: Box<dyn std::io::Read + Send> = Box::new(child.stderr.take().unwrap());
        for mut r in [out, err] {
            let log = log.clone();
            readers.push(std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    match r.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => log
                            .lock()
                            .unwrap()
                            .push_str(&String::from_utf8_lossy(&buf[..n])),
                    }
                }
            }));
        }
        Self {
            child,
            log,
            readers,
        }
    }

    fn log(&self) -> String {
        self.log.lock().unwrap().clone()
    }

    fn wait_listening(&mut self, port: u16, within: Duration) {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                return;
            }
            if let Some(status) = self.child.try_wait().unwrap() {
                panic!("ingress exited early: {status}\n{}", self.log());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("ingress did not listen on {port}\n{}", self.log());
    }

    fn sigterm(&self) {
        assert!(
            Command::new("kill")
                .args(["-TERM", &self.child.id().to_string()])
                .status()
                .unwrap()
                .success()
        );
    }

    fn wait_exit(&mut self, within: Duration) -> std::process::ExitStatus {
        let deadline = Instant::now() + within;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            if Instant::now() > deadline {
                let _ = self.child.kill();
                panic!("ingress did not exit within {within:?}\n{}", self.log());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn finish(mut self) -> String {
        if self.child.try_wait().unwrap().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        for r in self.readers.drain(..) {
            let _ = r.join();
        }
        self.log()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

async fn post_line(port: u16, body: Vec<u8>, signature: &str) -> u16 {
    reqwest::Client::new()
        .post(format!(
            "http://127.0.0.1:{port}{}",
            agents_channel_line::WEBHOOK_PATH
        ))
        .header(agents_channel_line::webhook::SIGNATURE_HEADER, signature)
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

fn line_body(event_id: &str, text: &str) -> Vec<u8> {
    webhook_body(&[j::text(
        event_id,
        j::user_source("U0123456789abcdef0123456789abcdef"),
        &format!("{event_id}-m"),
        &format!("{event_id}-rt"),
        text,
        None,
    )])
}

/// Every row of `inbound_events` as `(id, state, has payload)`, read with a
/// plain read-only connection (no claims, no migrations).
async fn inbound_rows(db: &Path) -> Vec<(String, String, bool)> {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(db)
                .read_only(true),
        )
        .await
        .unwrap();
    let rows: Vec<(String, String, bool)> =
        sqlx::query_as("SELECT id, state, payload IS NOT NULL FROM inbound_events ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    pool.close().await;
    rows
}

async fn table_names(db: &Path) -> Vec<String> {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(db)
                .read_only(true),
        )
        .await
        .unwrap();
    let names: Vec<(String,)> =
        sqlx::query_as("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .fetch_all(&pool)
            .await
            .unwrap();
    pool.close().await;
    names.into_iter().map(|(n,)| n).collect()
}

fn assert_no_secrets(log: &str) {
    for secret in [MASTER_KEY, P_LINE_SECRET, P_LINE_TOKEN] {
        assert!(!log.contains(secret), "secret in the log:\n{log}");
    }
}

/// 5.3: signed webhook saved as pending -> 200; bad signature -> 401 and
/// nothing saved; SIGTERM -> exit 0 within 15 s.
#[tokio::test]
async fn ingress_process_saves_signed_webhook_refuses_bad_signature_and_stops_on_sigterm() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let db = data.join("agents.db");
    drop(Store::open(&db).await.unwrap());
    let port = free_port();
    let cfg = dir.path().join("agents.toml");
    std::fs::write(&cfg, ingress_config(&data, &format!("127.0.0.1:{port}"))).unwrap();

    let mut ing = Running::spawn(ingress_cmd(&cfg));
    ing.wait_listening(port, Duration::from_secs(20));

    let content = "private message content 5b7e";
    let body = line_body("BLINDEV1", content);
    let good = sign(P_LINE_SECRET.as_bytes(), &body);
    assert_eq!(post_line(port, body.clone(), &good).await, 200);

    // Saved before the 200: the row is there right away, pending, with its
    // payload (the worker has not seen it).
    let rows = inbound_rows(&db).await;
    assert_eq!(
        rows,
        vec![("line:BLINDEV1".to_owned(), "pending".to_owned(), true)]
    );

    // A body signed with another secret, and a tampered body.
    let other = line_body("BLINDEV2", "x");
    let wrong = sign(b"some-other-secret", &other);
    assert_eq!(post_line(port, other, &wrong).await, 401);
    let mut tampered = line_body("BLINDEV3", "y");
    let sig = sign(P_LINE_SECRET.as_bytes(), &tampered);
    tampered.push(b' ');
    assert_eq!(post_line(port, tampered, &sig).await, 401);
    assert_eq!(inbound_rows(&db).await.len(), 1, "nothing else saved");

    // A LINE redelivery of the same event is acknowledged and deduplicated.
    assert_eq!(post_line(port, body, &good).await, 200);
    assert_eq!(inbound_rows(&db).await.len(), 1);

    let started = Instant::now();
    ing.sigterm();
    let status = ing.wait_exit(Duration::from_secs(15));
    assert!(status.success(), "exit status {status}");
    assert!(started.elapsed() < Duration::from_secs(15));
    let log = ing.finish();
    assert_no_secrets(&log);
    assert!(!log.contains(content), "message content in the log:\n{log}");
    // The event survives the ingress stopping.
    assert_eq!(
        inbound_rows(&db).await,
        vec![("line:BLINDEV1".to_owned(), "pending".to_owned(), true)]
    );
}

/// D10: against an empty (unmigrated) database the ingress keeps running,
/// says it waits for the migrations and creates no tables; once the worker
/// migrated the file it serves the webhook.
#[tokio::test]
async fn ingress_process_waits_for_the_worker_to_migrate() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let db = data.join("agents.db");
    std::fs::write(&db, b"").unwrap();
    let port = free_port();
    let cfg = dir.path().join("agents.toml");
    std::fs::write(&cfg, ingress_config(&data, &format!("127.0.0.1:{port}"))).unwrap();

    let mut ing = Running::spawn(ingress_cmd(&cfg));
    // Wait for the "waiting for migrations" line while it keeps running.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(status) = ing.child.try_wait().unwrap() {
            panic!(
                "ingress exited on an unmigrated db: {status}\n{}",
                ing.log()
            );
        }
        if ing.log().to_lowercase().contains("migrat") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no migration wait message:\n{}",
            ing.log()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    // Give it a retry round (5 s) to prove it neither exits nor migrates.
    std::thread::sleep(Duration::from_secs(6));
    assert!(ing.child.try_wait().unwrap().is_none(), "{}", ing.log());
    let tables = table_names(&db).await;
    assert!(
        !tables
            .iter()
            .any(|t| t == "_sqlx_migrations" || t == "inbound_events"),
        "the ingress created tables: {tables:?}"
    );

    // The worker migrates.
    drop(Store::open(&db).await.unwrap());
    ing.wait_listening(port, Duration::from_secs(20));
    let body = line_body("BLINDMIG1", "after migration");
    let sig = sign(P_LINE_SECRET.as_bytes(), &body);
    assert_eq!(post_line(port, body, &sig).await, 200);
    assert_eq!(
        inbound_rows(&db).await,
        vec![("line:BLINDMIG1".to_owned(), "pending".to_owned(), true)]
    );

    ing.sigterm();
    assert!(ing.wait_exit(Duration::from_secs(15)).success());
    assert_no_secrets(&ing.finish());
}

/// 5.4 / D11: a non-loopback listen address without `allow_public_listen`
/// is refused (non-zero exit), and nothing is served.
#[tokio::test]
async fn ingress_process_refuses_public_listen_without_opt_in() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    drop(Store::open(data.join("agents.db")).await.unwrap());
    let port = free_port();
    let cfg = dir.path().join("agents.toml");
    std::fs::write(&cfg, ingress_config(&data, &format!("0.0.0.0:{port}"))).unwrap();

    let mut ing = Running::spawn(ingress_cmd(&cfg));
    let status = ing.wait_exit(Duration::from_secs(15));
    assert!(!status.success(), "public listen accepted");
    assert!(TcpStream::connect(("127.0.0.1", port)).is_err());
    let log = ing.finish();
    assert!(log.contains("allow_public_listen"), "{log}");
    assert_no_secrets(&log);
}

// ======================================================================
// The embedded worker: replay after the consumer starts
// ======================================================================

const SECRET: &str = "line-channel-secret";
const TOKEN: &str = "line-access-token-SECRET-123";
const CONSOLE: &str = "https://agents.example.com/";
const GUILD: &str = "300000000000000001";
const CHANNEL: &str = "300000000000000002";
const BOT_USER: &str = "300000000000000003";
const THREAD: &str = "300000000000000009";

fn group(n: u8) -> String {
    format!("C{:032x}", u128::from(n) + 0xbee0)
}

fn snowflake(n: u64) -> String {
    let ms = u64::try_from(Utc::now().timestamp_millis()).unwrap() - 1_420_070_400_000;
    ((ms << 22) + n).to_string()
}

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

struct Worker {
    _dir: TempDir,
    db: std::path::PathBuf,
    store: Store,
    provider: FakeProvider,
    discord: Arc<Discord>,
    line_api: Arc<FakeLineApi>,
    line: Arc<LineService>,
    assembly: Assembly,
    discord_dispatch: Arc<DiscordDispatch>,
    router: axum::Router,
    queue: InboundQueue,
    wake: Arc<Notify>,
    consumer: Option<(watch::Sender<bool>, tokio::task::JoinHandle<()>)>,
    _stop_line: watch::Sender<bool>,
    _cancel: watch::Sender<bool>,
}

/// The worker with its ingress side (queue sink + LINE webhook router) but
/// with the consumer not started yet.
async fn worker_stopped() -> Worker {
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
    tokio::time::sleep(Duration::from_millis(100)).await;

    let w = Worker {
        _dir: dir,
        db: config.database_path(),
        store,
        provider,
        discord,
        line_api,
        line,
        assembly,
        discord_dispatch,
        router,
        queue,
        wake,
        consumer: None,
        _stop_line: stop_line,
        _cancel: cancel,
    };
    w.bind_discord().await;
    w
}

impl Worker {
    fn start(&mut self) {
        assert!(self.consumer.is_none());
        self.consumer = Some(start_consumer(
            &self.store,
            inbound_dispatchers(self.discord_dispatch.clone(), Some(&self.line)),
            Some(self.wake.clone()),
        ));
    }

    async fn stop(&mut self) {
        let (stop, task) = self.consumer.take().unwrap();
        stop_intake(&stop, task, &self.assembly.chat).await;
    }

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

    /// Saves a bot mention in [`CHANNEL`] as the gateway connection does;
    /// returns whether it was new.
    async fn discord_mention(&self, message_id: &str, text: &str) -> bool {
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
        self.queue.save(msg.to_inbound(&connection)).await.unwrap()
    }

    /// One `@OA` mention event in `group_id` with the given LINE timestamp.
    fn line_event(group_id: &str, event_id: &str, text: &str, ts: i64) -> serde_json::Value {
        let mut ev = j::text(
            event_id,
            j::group_source(group_id, "Uabc"),
            &format!("{event_id}-m"),
            &format!("{event_id}-rt"),
            &format!("@OA {text}"),
            Some((0, 3)),
        );
        ev["timestamp"] = serde_json::json!(ts);
        ev
    }

    async fn post_line(&self, events: &[serde_json::Value]) {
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

    async fn wait_for(&self, what: &str, done: impl Fn() -> bool) {
        for _ in 0..2000 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!(
            "timed out waiting for {what}; discord {:?}; line {:?}; requests {}",
            self.discord.log(),
            self.line_api.sent_texts(),
            self.provider.requests().len()
        );
    }

    /// The index of the first model request that mentions `text`.
    fn first_request_with(&self, text: &str) -> usize {
        self.provider
            .requests()
            .iter()
            .position(|r| messages_json(r).contains(text))
            .unwrap_or_else(|| panic!("no request mentions {text}"))
    }

    fn requests_with(&self, text: &str) -> usize {
        self.provider
            .requests()
            .iter()
            .filter(|r| messages_json(r).contains(text))
            .count()
    }

    async fn states(&self) -> Vec<(String, String, bool)> {
        inbound_rows(&self.db).await
    }
}

/// Spec "執行程序重啟期間持續接收" + "同一聊天室依序處理" + "每個事件最多處理
/// 一次": events saved while the consumer is stopped (including gateway
/// resends and LINE redeliveries) are processed once each after it starts,
/// in the order they were received per chat; nothing is sent while it is
/// stopped and nothing is redone after a consumer restart.
#[tokio::test]
async fn events_saved_while_the_worker_is_down_are_processed_in_order_once() {
    let mut w = worker_stopped().await;
    let g = group(1);
    w.bind_line(&g).await;
    for _ in 0..4 {
        w.provider.push_response(text_response("ok"));
    }

    // Discord: two mentions in the same channel, the first one resent by
    // the gateway.
    let m1 = snowflake(1);
    let m2 = snowflake(2);
    assert!(w.discord_mention(&m1, "d-first").await);
    assert!(w.discord_mention(&m2, "d-second").await);
    assert!(!w.discord_mention(&m1, "d-first").await, "resend deduped");

    // LINE: two mentions in one group, in separate deliveries; event ids
    // sort the other way round to the order of arrival, the timestamps
    // follow it (as LINE's do). The first one is redelivered.
    let base = Utc::now().timestamp_millis() - 1000;
    let e1 = Worker::line_event(&g, "ZZ-LINE-1", "l-first", base);
    let e2 = Worker::line_event(&g, "AA-LINE-2", "l-second", base + 400);
    w.post_line(std::slice::from_ref(&e1)).await;
    w.post_line(std::slice::from_ref(&e2)).await;
    w.post_line(std::slice::from_ref(&e1)).await;

    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(w.discord.log().is_empty(), "{:?}", w.discord.log());
    assert!(w.line_api.sent_texts().is_empty());
    assert!(w.provider.requests().is_empty());
    let pending = w.states().await;
    assert_eq!(pending.len(), 4, "{pending:?}");
    assert!(
        pending.iter().all(|(_, s, p)| s == "pending" && *p),
        "{pending:?}"
    );

    // The worker starts.
    w.start();
    w.wait_for("all four runs", || {
        w.provider.requests().len() >= 4
            && w.line_api.sent_texts().len() >= 2
            && w.discord
                .log()
                .iter()
                .filter(|l| l.starts_with(&format!("send {THREAD} ")))
                .count()
                >= 2
    })
    .await;
    // Let anything extra show up.
    tokio::time::sleep(Duration::from_millis(500)).await;

    // In order per chat: Discord dispatch order is the thread creation
    // order; the second run of each chat sees the first in its history.
    let log = w.discord.log();
    let threads: Vec<&String> = log.iter().filter(|l| l.starts_with("thread ")).collect();
    assert_eq!(
        threads,
        vec![
            &format!("thread {CHANNEL} {m1}"),
            &format!("thread {CHANNEL} {m2}")
        ],
        "{log:?}"
    );
    assert!(w.first_request_with("d-first") < w.first_request_with("d-second"));
    assert!(
        w.first_request_with("l-first") < w.first_request_with("l-second"),
        "LINE events of one group ran out of order"
    );

    // Exactly once.
    assert_eq!(w.provider.requests().len(), 4);
    assert_eq!(w.requests_with("d-second"), 1);
    assert_eq!(w.requests_with("l-second"), 1);
    assert_eq!(w.line_api.sent_texts().len(), 2);
    let states = w.states().await;
    assert_eq!(states.len(), 4, "{states:?}");
    assert!(
        states.iter().all(|(_, s, p)| s == "done" && !*p),
        "finished events keep no payload: {states:?}"
    );
    // No "shutting down" style notice anywhere.
    assert!(
        !log.iter().any(|l| l.to_lowercase().contains("shut")),
        "{log:?}"
    );

    // Resends after processing are still deduplicated, and a consumer
    // restart redoes nothing.
    assert!(!w.discord_mention(&m2, "d-second").await);
    w.post_line(std::slice::from_ref(&e2)).await;
    w.stop().await;
    w.start();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(w.provider.requests().len(), 4);
    assert_eq!(w.line_api.sent_texts().len(), 2);
    assert_eq!(
        w.discord
            .log()
            .iter()
            .filter(|l| l.starts_with("thread "))
            .count(),
        2
    );
    w.stop().await;
}

/// Spec "同一聊天室依序處理": two events of one LINE group that arrive in
/// one webhook with the same LINE timestamp are still handled in the order
/// the ingress received them (here the event ids sort the other way).
#[tokio::test]
async fn line_events_with_equal_timestamps_keep_their_arrival_order() {
    let mut w = worker_stopped().await;
    let g = group(2);
    w.bind_line(&g).await;
    for _ in 0..2 {
        w.provider.push_response(text_response("ok"));
    }
    let ts = Utc::now().timestamp_millis() - 1000;
    let e1 = Worker::line_event(&g, "ZZ-SAME-1", "t-first", ts);
    let e2 = Worker::line_event(&g, "AA-SAME-2", "t-second", ts);
    w.post_line(&[e1, e2]).await;

    w.start();
    w.wait_for("both runs", || {
        w.provider.requests().len() >= 2 && w.line_api.sent_texts().len() >= 2
    })
    .await;
    assert!(
        w.first_request_with("t-first") < w.first_request_with("t-second"),
        "same-timestamp LINE events of one group ran out of arrival order"
    );
    w.stop().await;
}

// ======================================================================
// Round 2
// ======================================================================

/// Spec "先保存再確認" / "資料庫無法寫入": when the ingress cannot save a
/// signed webhook it answers 500 (so LINE redelivers), never 200; once the
/// database accepts writes again the redelivery is saved.
#[tokio::test]
async fn ingress_process_answers_500_when_the_event_cannot_be_saved() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let db = data.join("agents.db");
    drop(Store::open(&db).await.unwrap());
    let port = free_port();
    let cfg = dir.path().join("agents.toml");
    std::fs::write(&cfg, ingress_config(&data, &format!("127.0.0.1:{port}"))).unwrap();

    let mut ing = Running::spawn(ingress_cmd(&cfg));
    ing.wait_listening(port, Duration::from_secs(20));

    // Make every insert into the queue fail, without touching the schema
    // the ingress may check.
    let rw = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&db))
        .await
        .unwrap();
    sqlx::query(
        "CREATE TRIGGER blind_block_inbound BEFORE INSERT ON inbound_events \
         BEGIN SELECT RAISE(ABORT, 'blocked by test'); END",
    )
    .execute(&rw)
    .await
    .unwrap();

    let body = line_body("BLIND500", "cannot be saved");
    let sig = sign(P_LINE_SECRET.as_bytes(), &body);
    assert_eq!(post_line(port, body.clone(), &sig).await, 500);
    assert!(inbound_rows(&db).await.is_empty());

    // Writable again: LINE's redelivery of the same event is saved.
    sqlx::query("DROP TRIGGER blind_block_inbound")
        .execute(&rw)
        .await
        .unwrap();
    rw.close().await;
    assert_eq!(post_line(port, body, &sig).await, 200);
    assert_eq!(
        inbound_rows(&db).await,
        vec![("line:BLIND500".to_owned(), "pending".to_owned(), true)]
    );

    ing.sigterm();
    assert!(ing.wait_exit(Duration::from_secs(15)).success());
    let log = ing.finish();
    assert_no_secrets(&log);
    assert!(
        !log.contains("cannot be saved"),
        "content in the log:\n{log}"
    );
}

const OTHER_CHANNEL: &str = "300000000000000005";

fn discord_message(
    channel: &str,
    message_id: &str,
    text: &str,
    mentions: bool,
) -> DiscordMessageV1 {
    DiscordMessageV1 {
        guild_id: Some(GUILD.into()),
        channel_id: channel.into(),
        message_id: message_id.into(),
        author_id: "300000000000000004".into(),
        author_display_name: "Mos".into(),
        author_is_bot: false,
        bot_user_id: BOT_USER.into(),
        mentions_bot: mentions,
        text: text.into(),
        attachments: vec![],
        placement: PlacementV1::Main,
    }
}

impl Worker {
    async fn save_discord(&self, channel: &str, message_id: &str, text: &str, mentions: bool) {
        let msg = discord_message(channel, message_id, text, mentions);
        let connection = agents_store::own_connection(TEST_TENANT_ID);
        assert!(self.queue.save(msg.to_inbound(&connection)).await.unwrap());
    }

    async fn row(&self, id: &str) -> (String, String, bool) {
        self.states()
            .await
            .into_iter()
            .find(|(i, _, _)| i == id)
            .unwrap_or_else(|| panic!("no row {id}"))
    }

    async fn wait_row_finished(&self, id: &str) -> (String, String, bool) {
        for _ in 0..1000 {
            let row = self.row(id).await;
            if row.1 != "pending" && row.1 != "claimed" {
                return row;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{id} never finished: {:?}", self.states().await);
    }
}

/// Spec "接收元件不做業務判斷" / "未綁定 channel 的一般訊息" and "不處理的
/// 訊息立即清除內容": a plain message in a channel no agent is bound to is
/// saved, the worker decides not to handle it, nothing is sent, and the row
/// no longer keeps the content.
#[tokio::test]
async fn unaddressed_message_is_saved_then_dropped_without_reply_or_content() {
    let mut w = worker_stopped().await;
    let m = snowflake(11);
    w.save_discord(OTHER_CHANNEL, &m, "just chatting 9q", false)
        .await;
    let id = format!("discord:msg:{m}");
    assert_eq!(w.row(&id).await, (id.clone(), "pending".to_owned(), true));

    w.start();
    let (_, state, payload) = w.wait_row_finished(&id).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(state == "done" || state == "skipped", "{state}");
    assert!(!payload, "content kept after deciding not to handle it");
    assert!(w.discord.log().is_empty(), "{:?}", w.discord.log());
    assert!(w.provider.requests().is_empty());
    w.stop().await;
}

/// Spec "重播時限" / "停機太久的訊息": a mention saved 2 hours before the
/// worker comes back is not handled; it is marked finished without its
/// content. A fresh mention in the same channel still runs.
#[tokio::test]
async fn events_older_than_the_replay_age_are_skipped() {
    let mut w = worker_stopped().await;
    w.provider.push_response(text_response("ok"));

    let old = snowflake(21);
    let msg = discord_message(CHANNEL, &old, "stale-mention-77", true);
    let connection = agents_store::own_connection(TEST_TENANT_ID);
    assert!(
        w.store
            .inbound_events()
            .insert_new(
                &msg.to_inbound(&connection),
                Utc::now() - chrono::Duration::hours(2)
            )
            .await
            .unwrap()
    );
    let fresh = snowflake(22);
    w.save_discord(CHANNEL, &fresh, "fresh-mention-88", true)
        .await;

    w.start();
    w.wait_for("the fresh run", || {
        w.discord
            .log()
            .iter()
            .any(|l| l.starts_with(&format!("send {THREAD} ")))
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    let (_, state, payload) = w.row(&format!("discord:msg:{old}")).await;
    assert_eq!(state, "skipped", "{:?}", w.states().await);
    assert!(!payload);
    assert_eq!(w.requests_with("stale-mention-77"), 0);
    assert_eq!(w.requests_with("fresh-mention-88"), 1);
    let threads: Vec<String> = w
        .discord
        .log()
        .into_iter()
        .filter(|l| l.starts_with("thread "))
        .collect();
    assert_eq!(threads, vec![format!("thread {CHANNEL} {fresh}")]);
    w.stop().await;
}

/// Spec "不同聊天室互不阻擋": while the run of one chat (a Discord channel or
/// a LINE group) hangs, the other chat's event is still handled.
#[tokio::test]
async fn a_busy_chat_does_not_hold_up_another_chat() {
    let mut w = worker_stopped().await;
    let g = group(3);
    w.bind_line(&g).await;
    w.provider.push_hang();
    w.provider.push_response(text_response("ok"));

    let m = snowflake(31);
    assert!(w.discord_mention(&m, "busy-discord").await);
    tokio::time::sleep(Duration::from_millis(20)).await;
    let e = Worker::line_event(
        &g,
        "LINE-INDEP-1",
        "independent-line",
        Utc::now().timestamp_millis() - 500,
    );
    w.post_line(std::slice::from_ref(&e)).await;

    w.start();
    // The fake model answers in call order, so whichever run asks first
    // hangs; the other chat must still get its reply meanwhile.
    let discord_replied = || {
        w.discord
            .log()
            .iter()
            .any(|l| l.starts_with(&format!("send {THREAD} ")))
    };
    w.wait_for("one chat's reply while the other hangs", || {
        w.provider.requests().len() >= 2
            && (discord_replied() || !w.line_api.sent_texts().is_empty())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(w.requests_with("busy-discord"), 1);
    assert_eq!(w.requests_with("independent-line"), 1);
    assert!(
        discord_replied() ^ !w.line_api.sent_texts().is_empty(),
        "exactly one chat replied, the other is still running"
    );
    // Design D4: an event is finished once its run is handed off, so the
    // hanging run keeps neither event claimed.
    for id in [format!("discord:msg:{m}"), "line:LINE-INDEP-1".to_owned()] {
        let (_, state, payload) = w.row(&id).await;
        assert_eq!(state, "done", "{id}");
        assert!(!payload, "{id}");
    }
    // Leave without a graceful stop: the hanging run would hold it.
    if let Some((stop, task)) = w.consumer.take() {
        let _ = stop.send(true);
        task.abort();
    }
    let _ = w._cancel.send(true);
}
