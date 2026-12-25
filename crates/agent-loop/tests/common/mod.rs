//! Shared harness for the loop tests: a file-backed store, the scripted
//! fake provider, the fake tool sandbox and a few test-only tools.

#![allow(dead_code)]

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_agent_loop::testing::FakeProvider;
use agents_agent_loop::{
    AgentLoop, ConversationTarget, LoopLimits, MessageContext, Pricing, RunInput, RunOutcome,
};
use agents_core::config::{PricingEntry, ProviderKind};
use agents_core::sandbox::{ExecRequest, Termination, ToolSandbox};
use agents_core::testing::agent_spec;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::tool::{Tool, ToolContext, ToolFatal, ToolOutput};
use agents_core::{AgentSpec, RunId};
use agents_store::{ConversationId, MessageRole, Store, StoredMessage};
use async_trait::async_trait;

pub mod openai;
use serde_json::{Value, json};

pub const MODEL: &str = "claude-opus-5-5";

pub fn pricing() -> Pricing {
    Pricing::new(vec![PricingEntry {
        provider: ProviderKind::Anthropic,
        model: MODEL.into(),
        input_per_mtok_micros: 4_000_000,
        output_per_mtok_micros: 20_000_000,
        cache_write_per_mtok_micros: 5_000_000,
        cache_read_per_mtok_micros: 200_000,
    }])
}

pub struct Harness {
    pub dir: tempfile::TempDir,
    pub store: Store,
    pub provider: FakeProvider,
    pub sandbox: FakeToolSandbox,
    pub agent: AgentSpec,
    pub limits: LoopLimits,
    pub pricing: Pricing,
}

impl Harness {
    pub async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("agents.db")).await.unwrap();
        let mut agent = agent_spec("alpha");
        agent.instructions = "You are Alpha. Be helpful.".into();
        agents_store::testing::register_test_agents(&store, std::slice::from_ref(&agent))
            .await
            .unwrap();
        Self {
            dir,
            store,
            provider: FakeProvider::new(),
            sandbox: FakeToolSandbox::new(),
            agent,
            limits: LoopLimits {
                run_timeout: Duration::from_secs(30),
                ..LoopLimits::default()
            },
            pricing: pricing(),
        }
    }

    /// Registers another agent in the store (its test tenant).
    pub async fn register(&self, agent: &AgentSpec) {
        agents_store::testing::register_test_agents(&self.store, std::slice::from_ref(agent))
            .await
            .unwrap();
    }

    pub fn db_path(&self) -> PathBuf {
        self.dir.path().join("agents.db")
    }

    /// Simulates a platform restart: a fresh store handle on the same file.
    pub async fn reopen(&mut self) {
        self.store = Store::open(self.db_path()).await.unwrap();
    }

    pub fn agent_loop(&self) -> AgentLoop {
        AgentLoop::new(
            Arc::new(self.provider.clone()),
            self.store.clone(),
            self.pricing.clone(),
            self.limits,
        )
    }

    pub fn input(&self, key: &str, text: &str, tools: Vec<Arc<dyn Tool>>) -> RunInput<'_> {
        self.input_with(RunId::new(), thread(key), text, tools)
    }

    pub fn input_with(
        &self,
        run_id: RunId,
        conversation: ConversationTarget,
        text: &str,
        tools: Vec<Arc<dyn Tool>>,
    ) -> RunInput<'_> {
        RunInput {
            agent: &self.agent,
            run_id,
            conversation,
            user_text: text.into(),
            context: MessageContext {
                sent_at: None,
                user_name: Some("tester".into()),
                ..Default::default()
            },
            tools,
            observer: None,
            skills: Vec::new(),
            trace: None,
            sandbox: Arc::new(self.sandbox.clone()) as Arc<dyn ToolSandbox>,
        }
    }

    pub async fn run(&self, key: &str, text: &str, tools: Vec<Arc<dyn Tool>>) -> RunOutcome {
        self.agent_loop().run(self.input(key, text, tools)).await
    }

    pub async fn history(&self, conversation: ConversationId) -> Vec<StoredMessage> {
        self.store
            .conversation_messages(&self.agent.id, conversation)
            .await
            .unwrap()
    }

    pub async fn usage_rows(&self) -> Vec<UsageRow> {
        usage_rows(&self.db_path()).await
    }
}

pub fn thread(key: &str) -> ConversationTarget {
    ConversationTarget::Continue {
        channel_kind: "discord".into(),
        conversation_key: key.into(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct UsageRow {
    pub agent_id: String,
    pub conversation_id: Option<String>,
    pub run_id: String,
    pub provider: String,
    pub model: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cost_micros: i64,
}

/// Reads all `model_usage` rows straight from the database file.
pub async fn usage_rows(path: &std::path::Path) -> Vec<UsageRow> {
    let url = format!("sqlite://{}", path.display());
    let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
    let rows: Vec<UsageRow> = sqlx::query_as(
        // `agent_id` is the agent's slug, joined from `agents`.
        "SELECT a.slug AS agent_id, u.conversation_id, u.run_id, u.provider, u.model,
                u.input_tokens, u.output_tokens, u.cost_micros
         FROM model_usage u LEFT JOIN agents a ON a.agent_key = u.agent_key ORDER BY u.id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    pool.close().await;
    rows
}

/// Asserts the history alternates validly: every assistant `tool_use` is
/// answered by `tool_result` blocks in the next message.
pub fn assert_history_valid(history: &[StoredMessage]) {
    for (i, m) in history.iter().enumerate() {
        if m.role != MessageRole::Assistant {
            continue;
        }
        let ids: Vec<&str> = m
            .content
            .as_array()
            .into_iter()
            .flatten()
            .filter(|b| b["type"] == "tool_use")
            .map(|b| b["id"].as_str().unwrap())
            .collect();
        if ids.is_empty() {
            continue;
        }
        let next = history
            .get(i + 1)
            .unwrap_or_else(|| panic!("tool_use at seq {} without results", m.seq));
        assert_eq!(next.role, MessageRole::User);
        let answered: Vec<&str> = next
            .content
            .as_array()
            .unwrap()
            .iter()
            .filter(|b| b["type"] == "tool_result")
            .map(|b| b["tool_use_id"].as_str().unwrap())
            .collect();
        assert_eq!(answered, ids, "results must answer every tool_use in order");
    }
}

/// The `tool_result` blocks of the last message of a request.
pub fn last_tool_results(req: &agents_model::MessagesRequest) -> Vec<Value> {
    let last = req.messages.last().unwrap();
    assert_eq!(last["role"], "user");
    last["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|b| b["type"] == "tool_result")
        .cloned()
        .collect()
}

pub type CallLog = Arc<Mutex<Vec<(String, Value)>>>;

type Handler = dyn Fn(&Value) -> ToolOutput + Send + Sync;

/// A platform (or pretend-sandbox) tool that records its calls and answers
/// through `handler`.
pub struct RecordingTool {
    pub name: String,
    pub sandbox: bool,
    pub log: CallLog,
    pub delay: Option<Duration>,
    pub barrier: Option<Arc<tokio::sync::Barrier>>,
    handler: Box<Handler>,
}

impl RecordingTool {
    pub fn new(
        name: &str,
        log: &CallLog,
        handler: impl Fn(&Value) -> ToolOutput + Send + Sync + 'static,
    ) -> Self {
        Self {
            name: name.into(),
            sandbox: false,
            log: log.clone(),
            delay: None,
            barrier: None,
            handler: Box::new(handler),
        }
    }

    pub fn arc(self) -> Arc<dyn Tool> {
        Arc::new(self)
    }
}

#[async_trait]
impl Tool for RecordingTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn definition(&self) -> Value {
        json!({
            "name": self.name,
            "description": format!("test tool {}", self.name),
            "input_schema": {"type": "object", "properties": {"arg": {"type": "string"}}},
        })
    }

    fn uses_sandbox(&self) -> bool {
        self.sandbox
    }

    async fn call(&self, _ctx: &ToolContext<'_>, input: Value) -> Result<ToolOutput, ToolFatal> {
        self.log
            .lock()
            .unwrap()
            .push((self.name.clone(), input.clone()));
        if let Some(b) = &self.barrier {
            b.wait().await;
        }
        if let Some(d) = self.delay {
            tokio::time::sleep(d).await;
        }
        Ok((self.handler)(&input))
    }
}

/// A sandbox tool that runs `input.command` with `sh -c` in the run's
/// sandbox (a stand-in for the real `bash` tool built by another track).
pub struct ShellTool;

#[async_trait]
impl Tool for ShellTool {
    fn name(&self) -> &str {
        "shell"
    }

    fn definition(&self) -> Value {
        json!({
            "name": "shell",
            "description": "run a shell command",
            "input_schema": {"type": "object", "properties": {"command": {"type": "string"}},
                             "required": ["command"]},
        })
    }

    fn uses_sandbox(&self) -> bool {
        true
    }

    async fn call(&self, ctx: &ToolContext<'_>, input: Value) -> Result<ToolOutput, ToolFatal> {
        let Some(command) = input.get("command").and_then(Value::as_str) else {
            return Ok(ToolOutput::error("missing required parameter: command"));
        };
        let session = ctx.sandbox.session().await?;
        let mut req = ExecRequest::shell(command);
        req.max_output_bytes = ctx.max_result_bytes;
        let out = session.exec(req, ctx.sandbox.exec_timeout()).await?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        Ok(match (out.termination, out.exit_code) {
            (Termination::Exited, Some(0)) => ToolOutput::ok(text),
            (t, code) => ToolOutput::error(format!("{t:?} exit={code:?}\n{text}")),
        })
    }
}
