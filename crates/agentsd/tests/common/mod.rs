//! Shared helpers of the agentsd integration tests: the platform assembled
//! exactly like `agentsd run` assembles it ([`agentsd::app::assemble`]),
//! from a configuration file and agents created in the test tenant through
//! the store ([`agents_toml`]), with the scripted fake model provider and an
//! in-memory channel.

#![allow(dead_code)]

pub mod agents_toml;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::path::Path;
use std::sync::Arc;

use agents_agent_loop::testing::FakeProvider;
use agents_core::channel::SharedChannels;
use agents_core::channel::{Author, ConversationRef, InboundMessage};
use agents_core::config::Config;
use agents_core::sandbox::ToolSandbox;
use agents_core::testing::FakeChannel;
use agents_core::testing::TEST_TENANT_ID;
use agents_core::tool::Tool;
use agents_core::{AgentId, AgentSpec};
use agents_model::MessagesRequest;
use agents_scheduler::{ManualClock, NewScheduleRequest};
use agents_store::{ScheduleId, Store};
use agentsd::app::{Assembly, AssemblyDeps, assemble};
use chrono::{TimeZone, Utc};
use tempfile::TempDir;
use tokio::sync::watch;

pub const MODEL: &str = "claude-opus-5-5";

/// Configuration header; `{data_dir}` is replaced. Prices: 4 / 20 USD per
/// MTok in / out.
const HEADER: &str = r#"
data_dir = "{data_dir}"
public_url = "https://agents.example.com"
[runtime_image]
image = "agents-tools:dev"
[limits]
run_timeout_secs = 60
[model_provider]
kind = "anthropic"
model = "claude-opus-5-5"
[model_provider.price]
input_per_mtok_micros = 4000000
output_per_mtok_micros = 20000000
cache_write_per_mtok_micros = 5000000
cache_read_per_mtok_micros = 200000
"#;

/// An `[[agent]]` fixture table (see [`agents_toml`]).
pub fn agent_toml(id: &str, extra: &str) -> String {
    format!(
        "\n[[agent]]\nid = \"{id}\"\nname = \"{id}\"\ninstructions = \"You are {id}.\"\n{extra}\n"
    )
}

pub fn id(s: &str) -> AgentId {
    AgentId::new(s).unwrap()
}

/// The assembled platform.
pub struct Platform {
    pub dir: TempDir,
    pub config: Config,
    pub store: Store,
    pub provider: FakeProvider,
    pub channel: Arc<FakeChannel>,
    pub clock: Arc<ManualClock>,
    pub cancel: watch::Sender<bool>,
    pub assembly: Assembly,
}

pub struct Options {
    /// Extra TOML after the header (e.g. `[google]`).
    pub extra: String,
    /// `[[agent]]` fixture tables, created in the test tenant.
    pub agents: String,
    pub sandbox: Option<Arc<dyn ToolSandbox>>,
    pub gdrive_tools: Option<Vec<Arc<dyn Tool>>>,
    /// Use this directory as `data_dir` instead of a fresh temp dir.
    pub dir: Option<TempDir>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            extra: String::new(),
            agents: format!("{}{}", agent_toml("agent-a", ""), agent_toml("agent-b", "")),
            sandbox: None,
            gdrive_tools: None,
            dir: None,
        }
    }
}

/// The configuration file (the agents are not part of it).
pub fn config_text(data_dir: &Path, extra: &str, _agents: &str) -> String {
    format!(
        "{}{extra}",
        HEADER.replace("{data_dir}", &data_dir.display().to_string())
    )
}

impl Platform {
    pub async fn new() -> Self {
        Self::with(Options::default()).await
    }

    pub async fn with(o: Options) -> Self {
        let dir = o.dir.unwrap_or_else(|| tempfile::tempdir().unwrap());
        let text = config_text(dir.path(), &o.extra, &o.agents);
        let path = dir.path().join("agents.toml");
        std::fs::write(&path, &text).unwrap();
        let mut config = Config::load(&path).unwrap();
        // The single test tenant may use the whole platform-wide limit.
        config.tenants.default_max_concurrent_runs = config.limits.max_concurrent_runs as u32;
        let store = Store::open(config.database_path()).await.unwrap();
        agents_toml::create(&store, &o.agents, &config.data_dir, config.limits.resources).await;
        let provider = FakeProvider::new();
        let channel = Arc::new(FakeChannel::default());
        let clock = Arc::new(ManualClock::new(
            Utc.with_ymd_and_hms(2026, 11, 1, 8, 0, 0).unwrap(),
        ));
        let (cancel, cancel_rx) = watch::channel(false);
        let sandbox = o
            .sandbox
            .unwrap_or_else(|| Arc::new(agents_core::testing_tool_sandbox::FakeToolSandbox::new()));
        let assembly = assemble(AssemblyDeps {
            store: store.clone(),
            resolver: agentsd::app::platform_resolver(Arc::new(provider.clone())),
            sandbox,
            gdrive_tools: o.gdrive_tools,
            gcal_tools: None,
            github_tools: None,
            image_generation: None,
            drive: None,
            calendar: None,
            bots: None,
            channels: Some(Arc::new(SharedChannels::new(vec![channel.clone()]))),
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
        Self {
            dir,
            config,
            store,
            provider,
            channel,
            clock,
            cancel,
            assembly,
        }
    }

    pub fn agent(&self, id: &str) -> AgentSpec {
        self.assembly
            .directory
            .by_slug(TEST_TENANT_ID, &self.id(id))
            .unwrap()
    }

    fn id(&self, s: &str) -> AgentId {
        id(s)
    }

    pub async fn bind(&self, channel: &str, agent: &str) {
        self.store
            .bind_channel(FakeChannel::KIND, channel, &id(agent), "admin")
            .await
            .unwrap();
    }

    /// Delivers a message to the chat handler and returns the reply text.
    pub async fn say(&self, channel: &str, thread: &str, text: &str) -> String {
        let before = self.sent_texts().len();
        self.assembly
            .chat
            .handle_for(TEST_TENANT_ID, message(channel, thread, text))
            .await;
        let sent = self.sent_texts();
        assert_eq!(sent.len(), before + 1, "exactly one reply per message");
        sent.last().unwrap().clone()
    }

    pub fn sent_texts(&self) -> Vec<String> {
        self.channel
            .sent
            .lock()
            .unwrap()
            .iter()
            .map(|(_, m)| m.text.clone())
            .collect()
    }

    pub fn requests(&self) -> Vec<MessagesRequest> {
        self.provider.requests()
    }

    pub async fn add_schedule(&self, agent: &str, channel: &str, prompt: &str) -> ScheduleId {
        // Results may only go to a channel bound to the agent.
        let key = self
            .store
            .tenant(TEST_TENANT_ID)
            .agent_by_slug(&id(agent))
            .await
            .unwrap()
            .key();
        self.store
            .tenant(TEST_TENANT_ID)
            .bind_channel(FakeChannel::KIND, channel, key, "admin")
            .await
            .unwrap();
        self.assembly
            .scheduler
            .service(TEST_TENANT_ID)
            .add(
                &id(agent),
                NewScheduleRequest {
                    channel_kind: FakeChannel::KIND.into(),
                    channel_key: channel.into(),
                    cron: "0 9 * * *".into(),
                    timezone: "UTC".into(),
                    prompt: prompt.into(),
                    created_by: "admin".into(),
                },
            )
            .await
            .unwrap()
            .id
    }

    pub async fn run_schedule_now(&self, agent: &str, schedule: ScheduleId) {
        self.assembly
            .scheduler
            .service(TEST_TENANT_ID)
            .run_now(&id(agent), schedule)
            .await
            .unwrap();
        self.assembly.scheduler.wait_idle().await;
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

/// The JSON text of a request's messages.
pub fn messages_json(req: &MessagesRequest) -> String {
    serde_json::to_string(&req.messages).unwrap()
}

/// Names of the tools offered in a request.
pub fn tool_names(req: &MessagesRequest) -> Vec<String> {
    req.tools
        .iter()
        .filter_map(|t| t["name"].as_str().map(str::to_owned))
        .collect()
}

/// Text of every `tool_result` block in the request's last message.
pub fn last_tool_result_text(req: &MessagesRequest) -> String {
    let last = req.messages.last().unwrap();
    let mut out = String::new();
    for block in last["content"].as_array().into_iter().flatten() {
        if block["type"] == "tool_result" {
            match &block["content"] {
                serde_json::Value::String(s) => out.push_str(s),
                serde_json::Value::Array(parts) => {
                    for p in parts {
                        if let Some(t) = p["text"].as_str() {
                            out.push_str(t);
                        }
                    }
                }
                _ => {}
            }
            out.push('\n');
        }
    }
    out
}

/// The worker's queue consumer as `agentsd run` starts it, with the given
/// dispatchers and a short poll interval (inbound-ingress-split D5). Stops
/// when the returned sender is dropped or set to `true`.
pub fn start_consumer(
    store: &Store,
    dispatchers: std::collections::HashMap<
        agents_store::InboundSource,
        Arc<dyn agents_core::inbound::InboundDispatch>,
    >,
    wake: Option<Arc<tokio::sync::Notify>>,
) -> (watch::Sender<bool>, tokio::task::JoinHandle<()>) {
    let config = Config::parse(&config_text(Path::new("/tmp"), "", "")).unwrap();
    let mut settings = agentsd::inbound::ConsumerSettings::from_config(&config);
    settings.poll_interval = std::time::Duration::from_millis(20);
    let consumer = agentsd::inbound::InboundConsumer::new(
        store.clone(),
        "test-worker",
        dispatchers,
        wake,
        settings,
    );
    let (stop, rx) = watch::channel(false);
    let task = tokio::spawn(consumer.run(rx));
    (stop, task)
}

/// [`start_consumer`] for LINE events only.
pub fn start_line_consumer(
    store: &Store,
    line: &agents_channel_line::LineService,
) -> (watch::Sender<bool>, tokio::task::JoinHandle<()>) {
    start_consumer(
        store,
        std::collections::HashMap::from([(agents_store::InboundSource::Line, line.dispatcher())]),
        None,
    )
}
