//! Shared harness of the wave-4 acceptance tests (independent tester): the
//! daemon assembled through the public `agentsd::app::assemble` from a
//! configuration file and a database prepared through the store, with a fake
//! Discord client, a scripted model provider, a fake tool sandbox and an
//! in-memory channel. The operator CLI is the real `agentsd` binary.

#![allow(dead_code)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agents_agent_loop::testing::FakeProvider;
use agents_channel_discord::{
    BotConnection, BotConnector, BotSession, StoreBotRegistry, SupervisorOptions,
    TenantServicesFactory,
};
use agents_core::channel::{
    Author, ConversationRef, InboundMessage, SharedChannels, TenantChannels,
};
use agents_core::config::Config;
use agents_core::testing::FakeChannel;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::{AgentId, AgentKey, TenantId};
use agents_scheduler::ManualClock;
use agents_store::{AgentDefinition, MasterKey, NewBot, SecretString, Store};
use agentsd::app::{Assembly, AssemblyDeps, BotDeps, assemble};
use chrono::{TimeZone, Utc};
use tokio::sync::watch;

pub const MASTER_KEY: &str = "QUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUE=";
pub const MODEL: &str = "claude-opus-5-5";

/// The bot token of tenant `owner`: unique and greppable.
pub fn token_of(owner: &str) -> String {
    format!("MT4-BOT-TOKEN-SECRET-{owner}-Zq9x")
}

pub fn config_text(data_dir: &Path, extra: &str) -> String {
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
{extra}
"#,
        data_dir.display()
    )
}

pub fn definition(slug: &str, instructions: &str) -> AgentDefinition {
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

pub fn master() -> MasterKey {
    MasterKey::from_base64(MASTER_KEY).unwrap()
}

/// A tenant with a registered bot and an agent `helper` bound to channel
/// `chan` (the same slug and channel id in every tenant).
pub async fn tenant_with_agent(store: &Store, name: &str, owner: &str) -> (TenantId, AgentKey) {
    let tenant = store
        .operator()
        .create_tenant(name, owner)
        .await
        .unwrap()
        .id;
    let ts = store.tenant(tenant);
    ts.set_bot(
        &master(),
        &NewBot {
            application_id: format!("app-{owner}"),
            bot_user_id: format!("bot-{owner}"),
            bot_name: name.to_owned(),
            token: SecretString::new(token_of(owner)),
        },
    )
    .await
    .unwrap();
    let agent = ts
        .create_agent(definition(
            "helper",
            &format!("You are the helper of {name}."),
        ))
        .await
        .unwrap();
    ts.bind_channel(FakeChannel::KIND, "chan", agent.key, "admin")
        .await
        .unwrap();
    (tenant, agent.key)
}

// ----------------------------------------------------------- fake Discord

#[derive(Default)]
pub struct FakeDiscord {
    connections: Mutex<HashMap<TenantId, Vec<Arc<AtomicBool>>>>,
    /// Tokens the client received, per tenant.
    pub tokens: Mutex<Vec<(TenantId, String)>>,
    services: Mutex<Option<Arc<dyn TenantServicesFactory>>>,
}

impl FakeDiscord {
    pub fn opened(&self, tenant: TenantId) -> usize {
        self.connections
            .lock()
            .unwrap()
            .get(&tenant)
            .map_or(0, Vec::len)
    }

    pub fn live(&self, tenant: TenantId) -> usize {
        self.connections
            .lock()
            .unwrap()
            .get(&tenant)
            .map_or(0, |c| c.iter().filter(|a| a.load(Ordering::SeqCst)).count())
    }

    pub fn services(&self) -> Arc<dyn TenantServicesFactory> {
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
        self.0
            .tokens
            .lock()
            .unwrap()
            .push((session.tenant, session.token.expose().to_owned()));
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

pub struct Daemon {
    pub dir: tempfile::TempDir,
    pub config_path: PathBuf,
    pub config: Config,
    pub store: Store,
    pub provider: FakeProvider,
    pub sandbox: FakeToolSandbox,
    pub channel: Arc<FakeChannel>,
    pub discord: Arc<FakeDiscord>,
    pub clock: Arc<ManualClock>,
    pub asm: Assembly,
    stop: watch::Sender<bool>,
    _cancel: watch::Sender<bool>,
}

pub struct Opts {
    /// Spawn the `tenant_events` poller with the production interval.
    pub poller: bool,
    pub extra_config: String,
}

impl Default for Opts {
    fn default() -> Self {
        Self {
            poller: true,
            extra_config: String::new(),
        }
    }
}

impl Daemon {
    pub async fn start(setup: impl AsyncFnOnce(&Store, &Path)) -> Self {
        Self::start_with(Opts::default(), setup).await
    }

    pub async fn start_with(o: Opts, setup: impl AsyncFnOnce(&Store, &Path)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let config_path = dir.path().join("agents.toml");
        std::fs::write(&config_path, config_text(&data, &o.extra_config)).unwrap();
        let config = Config::load(&config_path).unwrap();
        let store = Store::open(config.database_path()).await.unwrap();
        setup(&store, &config.data_dir).await;

        let provider = FakeProvider::new();
        let sandbox = FakeToolSandbox::new();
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
            sandbox: Arc::new(sandbox.clone()),
            gdrive_tools: None,
            gcal_tools: None,
            github_tools: None,
            image_generation: None,
            drive: None,
            calendar: None,
            bots: Some(BotDeps {
                registry: Arc::new(StoreBotRegistry::new(store.clone(), master())),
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
        if o.poller {
            tokio::spawn(asm.events.clone().run_poller(async move {
                let mut rx = stop_rx;
                let _ = rx.wait_for(|s| *s).await;
            }));
        }
        asm.bots.as_ref().unwrap().flush().await;
        Self {
            dir,
            config_path,
            config,
            store,
            provider,
            sandbox,
            channel,
            discord,
            clock,
            asm,
            stop,
            _cancel: cancel,
        }
    }

    /// Runs the operator CLI against the daemon's database (another
    /// process). Returns stdout + stderr.
    pub fn cli(&self, args: &[&str]) -> String {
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

    /// Delivers a message through the tenant's bot services, as its gateway
    /// connection would, in the background.
    pub fn deliver(
        &self,
        tenant: TenantId,
        thread: &str,
        text: &str,
    ) -> tokio::task::JoinHandle<()> {
        let handler = self.discord.services().services(tenant).handler;
        let msg = message("chan", thread, text);
        tokio::spawn(async move { handler.handle(msg).await })
    }

    pub fn replies(&self) -> Vec<String> {
        self.channel
            .sent
            .lock()
            .unwrap()
            .iter()
            .map(|(_, m)| m.text.clone())
            .collect()
    }

    pub fn request_json(&self) -> Vec<String> {
        self.provider
            .requests()
            .iter()
            .map(|r| {
                format!(
                    "{}{}{}",
                    serde_json::to_string(&r.system).unwrap(),
                    serde_json::to_string(&r.messages).unwrap(),
                    serde_json::to_string(&r.tools).unwrap()
                )
            })
            .collect()
    }

    pub fn stop_poller(&self) {
        let _ = self.stop.send(true);
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
    }
}

pub fn message(channel: &str, thread: &str, text: &str) -> InboundMessage {
    let message_id = format!("m-{}", uuid::Uuid::new_v4().simple());
    InboundMessage {
        route: Default::default(),
        conversation: ConversationRef {
            channel_kind: FakeChannel::KIND.into(),
            channel_key: channel.into(),
            conversation_key: thread.into(),
        },
        source: agents_core::channel::MessageRef {
            channel_kind: FakeChannel::KIND.into(),
            channel_key: thread.into(),
            message_id: message_id.clone(),
        },
        message_id,
        author: Author {
            id: "u1".into(),
            display_name: "Mos".into(),
        },
        text: text.into(),
        attachments: vec![],
    }
}

pub async fn wait_until(what: &str, limit: Duration, mut done: impl FnMut() -> bool) -> Duration {
    let start = Instant::now();
    while !done() {
        assert!(
            start.elapsed() < limit,
            "timed out after {limit:?} waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    start.elapsed()
}

/// Collects the setup's ids out of the async setup closure.
pub type Ids = Arc<Mutex<Vec<(TenantId, AgentKey)>>>;

pub fn ids() -> Ids {
    Arc::new(Mutex::new(Vec::new()))
}
