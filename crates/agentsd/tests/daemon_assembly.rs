//! Multi-tenancy 8.2 / 5.1: the daemon assembled from the database, with a
//! fake Discord client, provider and sandbox.
//!
//! - `agentsd tenant suspend` (the operator CLI, another process) while the
//!   daemon runs: within the poll interval (2 s, plus a small margin) the
//!   tenant's bot disconnects and its in-flight run is cancelled; `resume`
//!   reconnects it. Another tenant is unaffected.
//! - Inbound messages are bound to the connection's tenant through the
//!   per-tenant services.
//! - An agent edited through the console's write path (the shared
//!   directory and the console event sink) is used by the next run without
//!   a restart.
//! - A workspace left in `deleting` by a crash is deleted at startup.
//! - Scheduled runs: no firing while suspended, catch-up after resume, and
//!   a `skipped` / `quota` record when the quota is used up.

mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agents_agent_loop::testing::{FakeProvider, text_response};
use agents_channel_discord::{
    BotConnection, BotConnector, BotSession, StoreBotRegistry, SupervisorOptions,
    TenantServicesFactory,
};
use agents_core::channel::{SharedChannels, TenantChannels};
use agents_core::testing::FakeChannel;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::{AgentId, AgentKey, TenantId};
use agents_scheduler::{ManualClock, NewScheduleRequest};
use agents_store::{AgentDefinition, MasterKey, NewBot, SecretString, Store};
use agents_tenancy::TenantEvent;
use agents_web::console::{ConsoleEvent, TenantEventSink};
use agentsd::app::{Assembly, AssemblyDeps, BotDeps, assemble};
use chrono::{TimeZone, Utc};
use tokio::sync::watch;

const MASTER_KEY: &str = "QUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUE=";
const MODEL: &str = "claude-opus-5-5";
/// The poll interval plus a margin for a loaded test machine.
const WITHIN: Duration = Duration::from_millis(3500);

// ----------------------------------------------------------- fake Discord

#[derive(Default)]
struct FakeDiscord {
    /// Per tenant: one flag per connection opened, `false` once shut down.
    connections: Mutex<HashMap<TenantId, Vec<Arc<AtomicBool>>>>,
    services: Mutex<Option<Arc<dyn TenantServicesFactory>>>,
}

impl FakeDiscord {
    fn opened(&self, tenant: TenantId) -> usize {
        self.connections
            .lock()
            .unwrap()
            .get(&tenant)
            .map_or(0, Vec::len)
    }

    fn live(&self, tenant: TenantId) -> usize {
        self.connections
            .lock()
            .unwrap()
            .get(&tenant)
            .map_or(0, |c| c.iter().filter(|a| a.load(Ordering::SeqCst)).count())
    }

    fn services(&self) -> Arc<dyn TenantServicesFactory> {
        self.services.lock().unwrap().clone().unwrap()
    }
}

struct FakeConnection(Arc<AtomicBool>);

impl BotConnection for FakeConnection {
    fn shutdown(&self) {
        self.0.store(false, Ordering::SeqCst);
    }

    fn update_commands(&self, _register: Vec<String>, _clear: Vec<String>) {}
}

struct FakeConnector(Arc<FakeDiscord>);

impl BotConnector for FakeConnector {
    fn connect(&self, session: BotSession) -> Box<dyn BotConnection> {
        // The token reaches the client, and only the client.
        assert!(session.token.expose().starts_with("bot-token-"));
        let alive = Arc::new(AtomicBool::new(true));
        self.0
            .connections
            .lock()
            .unwrap()
            .entry(session.tenant)
            .or_default()
            .push(alive.clone());
        Box::new(FakeConnection(alive))
    }
}

// ----------------------------------------------------------- the daemon

struct Daemon {
    dir: tempfile::TempDir,
    config_path: PathBuf,
    store: Store,
    provider: FakeProvider,
    channel: Arc<FakeChannel>,
    discord: Arc<FakeDiscord>,
    clock: Arc<ManualClock>,
    asm: Assembly,
    stop: watch::Sender<bool>,
    _cancel: watch::Sender<bool>,
}

fn config_text(data_dir: &Path) -> String {
    format!(
        r#"
data_dir = "{}"
public_url = "https://agents.example.com"
[runtime_image]
image = "agents-tools:dev"
[limits]
run_timeout_secs = 60
[model_provider]
kind = "anthropic"
model = "{MODEL}"
[model_provider.price]
input_per_mtok_micros = 4000000
output_per_mtok_micros = 20000000
cache_write_per_mtok_micros = 5000000
cache_read_per_mtok_micros = 200000
"#,
        data_dir.display()
    )
}

fn definition(slug: &str, instructions: &str) -> AgentDefinition {
    AgentDefinition {
        slug: AgentId::new(slug).unwrap(),
        name: slug.to_owned(),
        model: MODEL.to_owned(),
        effort: Default::default(),
        network: Default::default(),
        instructions: instructions.to_owned(),
        connectors: vec![],
        resources: None,
        disabled: false,
    }
}

/// A tenant with a registered bot and one agent bound to channel `chan`.
async fn tenant_with_agent(store: &Store, name: &str, owner: &str) -> (TenantId, AgentKey) {
    let tenant = store
        .operator()
        .create_tenant(name, owner)
        .await
        .unwrap()
        .id;
    let ts = store.tenant(tenant);
    ts.set_bot(
        &MasterKey::from_base64(MASTER_KEY).unwrap(),
        &NewBot {
            application_id: format!("app-{owner}"),
            bot_user_id: format!("bot-{owner}"),
            bot_name: name.to_owned(),
            token: SecretString::new(format!("bot-token-{owner}")),
        },
    )
    .await
    .unwrap();
    let agent = ts
        .create_agent(definition("helper", &format!("You help {name}.")))
        .await
        .unwrap();
    ts.bind_channel(FakeChannel::KIND, "chan", agent.key, "admin")
        .await
        .unwrap();
    (tenant, agent.key)
}

impl Daemon {
    async fn start(setup: impl AsyncFnOnce(&Store)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let config_path = dir.path().join("agents.toml");
        std::fs::write(&config_path, config_text(&data)).unwrap();
        let config = agents_core::config::Config::load(&config_path).unwrap();
        let store = Store::open(config.database_path()).await.unwrap();
        setup(&store).await;

        let provider = FakeProvider::new();
        let channel = Arc::new(FakeChannel::default());
        let discord = Arc::new(FakeDiscord::default());
        let clock = Arc::new(ManualClock::new(
            Utc.with_ymd_and_hms(2026, 11, 2, 8, 0, 0).unwrap(),
        ));
        let (cancel, cancel_rx) = watch::channel(false);
        let channels: Arc<dyn TenantChannels> =
            Arc::new(SharedChannels::new(vec![channel.clone()]));
        let fake = discord.clone();
        let asm = assemble(AssemblyDeps {
            store: store.clone(),
            resolver: agentsd::app::platform_resolver(Arc::new(provider.clone())),
            sandbox: Arc::new(FakeToolSandbox::new()),
            gdrive_tools: None,
            gcal_tools: None,
            github_tools: None,
            image_generation: None,
            drive: None,
            calendar: None,
            bots: Some(BotDeps {
                registry: Arc::new(StoreBotRegistry::new(
                    store.clone(),
                    MasterKey::from_base64(MASTER_KEY).unwrap(),
                )),
                connector: Box::new(move |services| {
                    *fake.services.lock().unwrap() = Some(services);
                    Arc::new(FakeConnector(fake))
                }),
                options: SupervisorOptions::default(),
                shared: None,
            }),
            channels: Some(channels),
            limits: config.limits.clone(),
            tenants: config.tenants.clone(),
            data_dir: config.data_dir.clone(),
            pricing: config.platform_pricing(),
            platform_model: None,
            cancel_runs: cancel_rx,
            clock: clock.clone(),
            http: reqwest::Client::new(),
            line: None,
            context_editing: None,
            compaction: None,
        })
        .await
        .unwrap();
        let (stop, stop_rx) = watch::channel(false);
        tokio::spawn(asm.events.clone().run_poller(async move {
            let mut rx = stop_rx;
            let _ = rx.wait_for(|s| *s).await;
        }));
        asm.bots.as_ref().unwrap().flush().await;
        Self {
            dir,
            config_path,
            store,
            provider,
            channel,
            discord,
            clock,
            asm,
            stop,
            _cancel: cancel,
        }
    }

    /// Runs the operator CLI against the daemon's database.
    fn cli(&self, args: &[&str]) -> String {
        let out = Command::new(env!("CARGO_BIN_EXE_agentsd"))
            .arg("--config")
            .arg(&self.config_path)
            .args(args)
            .env_remove("RUST_LOG")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "agentsd {args:?} failed:\n{text}");
        text
    }

    /// Delivers a message through the tenant's bot services (as its gateway
    /// connection would) in the background.
    fn deliver(&self, tenant: TenantId, text: &str) -> tokio::task::JoinHandle<()> {
        let handler = self.discord.services().services(tenant).handler;
        let msg = common::message("chan", "thread-1", text);
        tokio::spawn(async move { handler.handle(msg).await })
    }

    fn replies(&self) -> Vec<String> {
        self.channel
            .sent
            .lock()
            .unwrap()
            .iter()
            .map(|(_, m)| m.text.clone())
            .collect()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        let _ = &self.dir;
    }
}

async fn wait_until(what: &str, limit: Duration, mut done: impl FnMut() -> bool) -> Duration {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < limit, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    start.elapsed()
}

// ----------------------------------------------------------- tests

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cli_suspend_disconnects_the_bot_and_cancels_the_run_and_resume_reconnects() {
    let ids = Arc::new(Mutex::new(Vec::new()));
    let ids2 = ids.clone();
    let d = Daemon::start(async move |store: &Store| {
        let a = tenant_with_agent(store, "acme", "owner-a").await;
        let b = tenant_with_agent(store, "globex", "owner-b").await;
        ids2.lock().unwrap().extend([a, b]);
    })
    .await;
    let [(a, _), (b, _)] = ids.lock().unwrap()[..] else {
        unreachable!()
    };
    assert_eq!((d.discord.live(a), d.discord.live(b)), (1, 1));

    // A run of tenant A is in flight (the model call never returns).
    d.provider.push_hang();
    let run = d.deliver(a, "long task");
    wait_until("the model call", Duration::from_secs(5), || {
        d.provider.request_count() == 1
    })
    .await;
    assert!(!run.is_finished());

    let out = d.cli(&["tenant", "suspend", &a.to_string()]);
    assert!(!out.contains("bot-token"), "{out}");
    let took = wait_until("the bot to disconnect", WITHIN, || d.discord.live(a) == 0).await;
    tokio::time::timeout(WITHIN.saturating_sub(took), run)
        .await
        .expect("the in-flight run is cancelled in time")
        .unwrap();
    assert_eq!(d.provider.dropped_hangs(), 1, "the model call was dropped");
    assert_eq!(d.replies(), [agentsd::messages::STOPPED]);
    // Tenant B is unaffected.
    assert_eq!(d.discord.live(b), 1);
    assert_eq!(d.discord.opened(b), 1);

    // While suspended, a message is not run.
    d.deliver(a, "hello?").await.unwrap();
    assert_eq!(
        d.provider.request_count(),
        1,
        "no model call while suspended"
    );

    d.cli(&["tenant", "resume", &a.to_string()]);
    wait_until("the bot to reconnect", WITHIN, || d.discord.live(a) == 1).await;
    assert_eq!(d.discord.opened(a), 2);

    // Runs are accepted again, bound to tenant A's agent.
    d.provider.push_response(text_response("back online"));
    d.deliver(a, "are you there?").await.unwrap();
    assert_eq!(d.replies().last().unwrap(), "back online");
    let system = serde_json::to_string(&d.provider.requests().last().unwrap().system).unwrap();
    assert!(system.contains("You help acme."), "{system}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inbound_messages_are_bound_to_the_connections_tenant() {
    let ids = Arc::new(Mutex::new(Vec::new()));
    let ids2 = ids.clone();
    let d = Daemon::start(async move |store: &Store| {
        // Same slug, same channel id in both tenants.
        let t = tenant_with_agent(store, "acme", "owner-a").await;
        ids2.lock().unwrap().push(t);
        let t = tenant_with_agent(store, "globex", "owner-b").await;
        ids2.lock().unwrap().push(t);
    })
    .await;
    let [(a, _), (b, _)] = ids.lock().unwrap()[..] else {
        unreachable!()
    };
    d.provider.push_response(text_response("from a"));
    d.provider.push_response(text_response("from b"));
    d.deliver(a, "hi").await.unwrap();
    d.deliver(b, "hi").await.unwrap();
    let systems: Vec<String> = d
        .provider
        .requests()
        .iter()
        .map(|r| serde_json::to_string(&r.system).unwrap())
        .collect();
    assert!(systems[0].contains("You help acme.") && !systems[0].contains("globex"));
    assert!(systems[1].contains("You help globex.") && !systems[1].contains("acme"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn console_agent_edit_is_used_by_the_next_run_without_restart() {
    let ids = Arc::new(Mutex::new(Vec::new()));
    let ids2 = ids.clone();
    let d = Daemon::start(async move |store: &Store| {
        let t = tenant_with_agent(store, "acme", "owner-a").await;
        ids2.lock().unwrap().push(t);
    })
    .await;
    let (a, key) = ids.lock().unwrap()[0];
    d.provider.push_response(text_response("one"));
    d.deliver(a, "first").await.unwrap();

    // The console writes through the shared directory, then publishes the
    // change through its event sink (the daemon's event hub).
    let mut def = definition("helper", "You are the NEW helper of acme.");
    def.name = "Helper v2".into();
    d.asm.directory.update(a, key, def).await.unwrap().unwrap();
    d.asm
        .events
        .emit(ConsoleEvent::Tenant(TenantEvent::AgentChanged {
            tenant_id: a,
            key,
        }))
        .await
        .unwrap();

    d.provider.push_response(text_response("two"));
    d.deliver(a, "second").await.unwrap();
    let requests = d.provider.requests();
    let system = serde_json::to_string(&requests.last().unwrap().system).unwrap();
    assert!(
        system.contains("You are the NEW helper of acme."),
        "{system}"
    );
    // The scheduler sees the same directory.
    let svc = d.asm.scheduler.service(a);
    assert!(
        svc.list(&AgentId::new("helper").unwrap())
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn console_bot_and_deletion_events_reach_the_supervisor_in_process() {
    let ids = Arc::new(Mutex::new(Vec::new()));
    let ids2 = ids.clone();
    let d = Daemon::start(async move |store: &Store| {
        let t = tenant_with_agent(store, "acme", "owner-a").await;
        ids2.lock().unwrap().push(t);
    })
    .await;
    let (a, _) = ids.lock().unwrap()[0];
    let poll_cursor = d.asm.events.cursor().await;
    d.asm
        .events
        .emit(ConsoleEvent::Tenant(TenantEvent::BotChanged {
            tenant_id: a,
        }))
        .await
        .unwrap();
    d.asm.bots.as_ref().unwrap().flush().await;
    assert_eq!(d.discord.opened(a), 2, "reconnected with the current token");
    assert_eq!(d.discord.live(a), 1);
    // In-process events do not go through the log.
    assert_eq!(d.asm.events.cursor().await, poll_cursor);

    // Deleting the workspace (the console's sequence) takes the bot offline.
    d.store.operator().mark_deleting(a).await.unwrap();
    d.asm.directory.remove_tenant(a).await;
    d.store.tenant(a).delete_tenant().await.unwrap();
    d.asm
        .events
        .emit(ConsoleEvent::Tenant(TenantEvent::Deleted { tenant_id: a }))
        .await
        .unwrap();
    d.asm.bots.as_ref().unwrap().flush().await;
    assert_eq!(d.discord.live(a), 0);
    // The logged `deleted` row is polled once more; handling it again is
    // harmless.
    d.asm.events.poll_once().await.unwrap();
    assert!(d.asm.events.cursor().await > poll_cursor);
    assert_eq!(d.asm.events.poll_once().await.unwrap(), 0, "each row once");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn workspace_left_deleting_is_deleted_at_startup() {
    let ids = Arc::new(Mutex::new(Vec::new()));
    let ids2 = ids.clone();
    let d = Daemon::start(async move |store: &Store| {
        let a = tenant_with_agent(store, "acme", "owner-a").await;
        let b = tenant_with_agent(store, "globex", "owner-b").await;
        store.operator().mark_deleting(a.0).await.unwrap();
        ids2.lock().unwrap().extend([a, b]);
    })
    .await;
    let [(a, ka), (b, kb)] = ids.lock().unwrap()[..] else {
        unreachable!()
    };
    assert!(d.store.operator().tenant(a).await.unwrap().is_none());
    assert!(d.asm.directory.get_in(a, ka).is_none());
    assert_eq!(d.discord.opened(a), 0, "no bot for a deleted workspace");
    assert!(d.asm.directory.get_in(b, kb).is_some());
    assert_eq!(d.discord.live(b), 1);
}

// ----------------------------------------------------------- schedules

fn schedule_request() -> NewScheduleRequest {
    NewScheduleRequest {
        channel_kind: FakeChannel::KIND.into(),
        channel_key: "chan".into(),
        cron: "0 9 * * *".into(),
        timezone: "UTC".into(),
        prompt: "daily report".into(),
        created_by: "admin".into(),
    }
}

async fn runs(
    d: &Daemon,
    tenant: TenantId,
    key: AgentKey,
    id: agents_store::ScheduleId,
) -> Vec<agents_store::ScheduleRun> {
    d.store
        .tenant(tenant)
        .list_runs(key, id, 100)
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn suspended_tenant_does_not_fire_and_catches_up_after_resume() {
    let ids = Arc::new(Mutex::new(Vec::new()));
    let ids2 = ids.clone();
    let d = Daemon::start(async move |store: &Store| {
        let t = tenant_with_agent(store, "acme", "owner-a").await;
        ids2.lock().unwrap().push(t);
    })
    .await;
    let (a, key) = ids.lock().unwrap()[0];
    let helper = AgentId::new("helper").unwrap();
    let id = d
        .asm
        .scheduler
        .service(a)
        .add(&helper, schedule_request())
        .await
        .unwrap()
        .id;
    d.asm.scheduler.startup().await.unwrap();

    d.cli(&["tenant", "suspend", &a.to_string()]);
    // 09:00 passes while suspended: nothing fires, nothing is recorded.
    d.clock
        .set(Utc.with_ymd_and_hms(2026, 11, 2, 9, 0, 30).unwrap());
    d.asm.scheduler.tick().await.unwrap();
    d.asm.scheduler.wait_idle().await;
    assert!(runs(&d, a, key, id).await.is_empty());
    assert_eq!(d.provider.request_count(), 0);

    // Resumed within the catch-up window: exactly one catch-up run.
    d.cli(&["tenant", "resume", &a.to_string()]);
    d.asm.events.poll_once().await.unwrap();
    d.provider.push_response(text_response("report"));
    d.clock
        .set(Utc.with_ymd_and_hms(2026, 11, 2, 9, 20, 0).unwrap());
    d.asm.scheduler.tick().await.unwrap();
    d.asm.scheduler.wait_idle().await;
    d.asm.scheduler.tick().await.unwrap();
    d.asm.scheduler.wait_idle().await;
    assert_eq!(runs(&d, a, key, id).await.len(), 1);
    assert_eq!(d.provider.request_count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn quota_exhausted_records_a_quota_skip() {
    let ids = Arc::new(Mutex::new(Vec::new()));
    let ids2 = ids.clone();
    let d = Daemon::start(async move |store: &Store| {
        let t = tenant_with_agent(store, "acme", "owner-a").await;
        store
            .operator()
            .set_monthly_quota(t.0, Some(0))
            .await
            .unwrap();
        ids2.lock().unwrap().push(t);
    })
    .await;
    let (a, key) = ids.lock().unwrap()[0];
    let helper = AgentId::new("helper").unwrap();
    let id = d
        .asm
        .scheduler
        .service(a)
        .add(&helper, schedule_request())
        .await
        .unwrap()
        .id;
    d.clock
        .set(Utc.with_ymd_and_hms(2026, 11, 2, 9, 0, 30).unwrap());
    d.asm.scheduler.tick().await.unwrap();
    d.asm.scheduler.wait_idle().await;
    let recorded = runs(&d, a, key, id).await;
    assert_eq!(recorded.len(), 1, "{recorded:?}");
    assert_eq!(recorded[0].status, agents_store::RunStatus::Skipped);
    assert_eq!(recorded[0].detail, "quota");
    assert_eq!(d.provider.request_count(), 0);
}
