//! Shared helpers of the wave-3 acceptance tests (black-box, written by the
//! independent tester): a platform assembled through the public
//! `agentsd::app::assemble` from a configuration file, with a scripted model
//! provider, a fake tool sandbox and an in-memory channel.

#![allow(dead_code)]

#[path = "../common/agents_toml.rs"]
pub mod agents_toml;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::path::Path;
use std::sync::Arc;

use agents_agent_loop::testing::FakeProvider;
use agents_core::AgentId;
use agents_core::channel::{Author, ConversationRef, InboundMessage};
use agents_core::config::Config;
use agents_core::sandbox::ToolSandbox;
use agents_core::testing::FakeChannel;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::tool::Tool;
use agents_model::{MessagesRequest, ModelProvider};
use agents_scheduler::ManualClock;
use agents_store::Store;
use agentsd::app::{Assembly, AssemblyDeps, assemble};
use chrono::{TimeZone, Utc};
use tempfile::TempDir;
use tokio::sync::watch;

pub const SECRET_API_KEY: &str = "sk-ant-api03-ACCEPTANCE-SECRET-7f3a9b";
pub const SECRET_DISCORD: &str = "ACCEPTANCE-DISCORD-TOKEN-SECRET-55aa";
pub const SECRET_AWS_ID: &str = "AKIAACCEPTANCE7EXAMPLE";
pub const SECRET_AWS_KEY: &str = "acceptanceSecretAccessKey/abcdEXAMPLEKEY";
pub const SECRET_AWS_SESSION: &str = "ACCEPTANCE-SESSION-TOKEN-SECRET-9911";
pub const SECRET_BEDROCK_BEARER: &str = "ABSK-ACCEPTANCE-BEARER-SECRET-3c3c";
pub const SECRET_GOOGLE: &str = "ACCEPTANCE-GOOGLE-CLIENT-SECRET-77bb";
pub const SECRET_LINK: &str = "ACCEPTANCE-LINK-SIGNING-SECRET-4d4d";
pub const MASTER_KEY: &str = "QUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUE=";

pub fn all_secrets() -> Vec<&'static str> {
    vec![
        SECRET_API_KEY,
        SECRET_DISCORD,
        SECRET_AWS_ID,
        SECRET_AWS_KEY,
        SECRET_AWS_SESSION,
        SECRET_BEDROCK_BEARER,
        SECRET_GOOGLE,
        SECRET_LINK,
        MASTER_KEY,
    ]
}

/// Config header; `{data_dir}` and `{limits}` are replaced.
const HEADER: &str = r#"
data_dir = "{data_dir}"
public_url = "https://agents.example.com"
[server]
listen = "127.0.0.1:0"
[runtime_image]
image = "agents-tools:dev"
[limits]
{limits}
[model_provider]
kind = "anthropic"
model = "claude-opus-5-5"
[model_provider.price]
input_per_mtok_micros = 3000000
output_per_mtok_micros = 15000000
cache_write_per_mtok_micros = 3750000
cache_read_per_mtok_micros = 300000
"#;

/// The configuration file; `agents` are `[[agent]]` fixtures created in
/// the test tenant through the store, not part of the file.
pub fn config_text(data_dir: &Path, limits: &str, extra: &str, _agents: &str) -> String {
    format!(
        "{}{extra}",
        HEADER
            .replace("{data_dir}", &data_dir.display().to_string())
            .replace("{limits}", limits)
    )
}

pub fn agent(id: &str, extra: &str) -> String {
    format!(
        "\n[[agent]]\nid = \"{id}\"\nname = \"Agent {id}\"\ninstructions = \"You are agent {id}.\"\n{extra}\n"
    )
}

pub fn aid(s: &str) -> AgentId {
    AgentId::new(s).unwrap()
}

pub struct Opts {
    pub limits: String,
    pub extra: String,
    pub agents: String,
    pub provider: Option<Arc<dyn ModelProvider>>,
    pub sandbox: Option<Arc<dyn ToolSandbox>>,
    pub gdrive_tools: Option<Vec<Arc<dyn Tool>>>,
    pub gcal_tools: Option<Vec<Arc<dyn Tool>>>,
    pub github_tools: Option<Vec<Arc<dyn Tool>>>,
}

impl Default for Opts {
    fn default() -> Self {
        Self {
            limits: "run_timeout_secs = 30".into(),
            extra: String::new(),
            agents: format!("{}{}", agent("alpha", ""), agent("beta", "")),
            provider: None,
            sandbox: None,
            gdrive_tools: None,
            gcal_tools: None,
            github_tools: None,
        }
    }
}

pub struct Plat {
    pub dir: TempDir,
    pub config: Config,
    pub store: Store,
    pub fake: FakeProvider,
    pub sandbox: FakeToolSandbox,
    pub channel: Arc<FakeChannel>,
    pub clock: Arc<ManualClock>,
    pub cancel: watch::Sender<bool>,
    pub asm: Assembly,
}

impl Plat {
    pub async fn new() -> Self {
        Self::with(Opts::default()).await
    }

    pub async fn with(o: Opts) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agents.toml");
        std::fs::write(
            &path,
            config_text(dir.path(), &o.limits, &o.extra, &o.agents),
        )
        .unwrap();
        let mut config = Config::load(&path).unwrap();
        // The single test tenant may use the whole platform-wide limit.
        config.tenants.default_max_concurrent_runs = config.limits.max_concurrent_runs as u32;
        let store = Store::open(config.database_path()).await.unwrap();
        agents_toml::create(&store, &o.agents, &config.data_dir, config.limits.resources).await;
        let fake = FakeProvider::new();
        let sandbox = FakeToolSandbox::new();
        let channel = Arc::new(FakeChannel::default());
        let clock = Arc::new(ManualClock::new(
            Utc.with_ymd_and_hms(2026, 11, 2, 9, 30, 0).unwrap(),
        ));
        let (cancel, cancel_rx) = watch::channel(false);
        let provider: Arc<dyn ModelProvider> = o.provider.unwrap_or_else(|| Arc::new(fake.clone()));
        let sb: Arc<dyn ToolSandbox> = o.sandbox.unwrap_or_else(|| Arc::new(sandbox.clone()));
        let asm = assemble(AssemblyDeps {
            store: store.clone(),
            resolver: agentsd::app::platform_resolver(provider),
            sandbox: sb,
            gdrive_tools: o.gdrive_tools,
            gcal_tools: o.gcal_tools,
            github_tools: o.github_tools,
            image_generation: None,
            drive: None,
            calendar: None,
            bots: None,
            channels: Some(Arc::new(agents_core::channel::SharedChannels::new(vec![
                channel.clone(),
            ]))),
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
            fake,
            sandbox,
            channel,
            clock,
            cancel,
            asm,
        }
    }

    pub fn spec(&self, id: &str) -> agents_core::AgentSpec {
        self.asm
            .directory
            .by_slug(agents_core::testing::TEST_TENANT_ID, &aid(id))
            .unwrap()
    }

    pub async fn bind(&self, channel: &str, agent: &str) {
        self.store
            .bind_channel(FakeChannel::KIND, channel, &aid(agent), "admin")
            .await
            .unwrap();
    }

    pub fn sent(&self) -> Vec<String> {
        self.channel
            .sent
            .lock()
            .unwrap()
            .iter()
            .map(|(_, m)| m.text.clone())
            .collect()
    }

    /// Delivers one message and returns the single reply it produced.
    pub async fn say(&self, channel: &str, thread: &str, text: &str) -> String {
        self.say_msg(msg(channel, thread, text, "Tester")).await
    }

    pub async fn say_msg(&self, m: InboundMessage) -> String {
        let before = self.sent().len();
        self.asm
            .chat
            .handle_for(agents_core::testing::TEST_TENANT_ID, m)
            .await;
        let sent = self.sent();
        assert_eq!(sent.len(), before + 1, "exactly one reply per message");
        sent.last().unwrap().clone()
    }

    pub fn requests(&self) -> Vec<MessagesRequest> {
        self.fake.requests()
    }
}

pub fn msg(channel: &str, thread: &str, text: &str, author: &str) -> InboundMessage {
    let message_id = format!("m{}", uuid::Uuid::new_v4().simple());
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
            id: "u-1".into(),
            display_name: author.into(),
        },
        text: text.into(),
        attachments: vec![],
    }
}

/// Everything the model saw in a request (system, tools and messages).
pub fn request_json(req: &MessagesRequest) -> String {
    format!(
        "{}\n{}\n{}",
        serde_json::to_string(&req.system).unwrap(),
        serde_json::to_string(&req.tools).unwrap(),
        serde_json::to_string(&req.messages).unwrap()
    )
}

pub fn messages_json(req: &MessagesRequest) -> String {
    serde_json::to_string(&req.messages).unwrap()
}

pub fn tool_names(req: &MessagesRequest) -> Vec<String> {
    req.tools
        .iter()
        .filter_map(|t| t["name"].as_str().map(str::to_owned))
        .collect()
}

/// `tool_result` blocks of the request's last message.
pub fn last_tool_results(req: &MessagesRequest) -> Vec<serde_json::Value> {
    req.messages
        .last()
        .and_then(|m| m["content"].as_array())
        .map(|blocks| {
            blocks
                .iter()
                .filter(|b| b["type"] == "tool_result")
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// Concatenated text of a tool_result block's content.
pub fn tool_result_text(block: &serde_json::Value) -> String {
    match &block["content"] {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}
