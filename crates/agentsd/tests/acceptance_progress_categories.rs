//! Blind acceptance tests for discord-progress-feedback, agent-runtime spec
//! requirement "工具類別": the connector and schedule tools offered to the
//! model map to their user-facing categories, and the loop reports them so
//! (scenario 已知工具: Drive read_file -> "Google Drive").

use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_agent_loop::testing::{FakeProvider, text_response, tool_use_response};
use agents_agent_loop::{
    AgentLoop, ConversationTarget, LoopLimits, MessageContext, Pricing, RunEvent, RunInput,
    RunObserver, RunResult, ToolRegistry,
};
use agents_connector_gcal::{Gcal, GcalSettings};
use agents_connector_gdrive::{Gdrive, GdriveSettings, GoogleEndpoints};
use agents_core::agent::Effort;
use agents_core::channel::SharedChannels;
use agents_core::config::{PricingEntry, ProviderKind};
use agents_core::sandbox::{NetworkMode, ToolSandbox};
use agents_core::testing::{FakeChannel, agent_spec};
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::tool::ToolCategory;
use agents_core::{AgentId, ResourceLimits, RunId};
use agents_scheduler::{AllowAll, Scheduler, SchedulerDeps, SchedulerSettings, SystemClock};
use agents_store::{AgentDefinition, MasterKey, SecretString, Store};
use agents_tenancy::{AgentDirectory, DirectoryConfig, QuotaTracker, RunLimiter};
use agentsd::platform::DirectoryAgents;
use agentsd::runner::{AgentRunner, RunnerDeps};
use agentsd::schedule_tools::{ChatOrigin, NoProposalCards, SCHEDULE_TOOL_NAMES, ScheduleTooling};
use serde_json::json;
use tokio::sync::watch;

const MODEL: &str = "claude-opus-5-5";

fn pricing() -> Pricing {
    Pricing::new(vec![PricingEntry {
        provider: ProviderKind::Anthropic,
        model: MODEL.into(),
        input_per_mtok_micros: 4_000_000,
        output_per_mtok_micros: 20_000_000,
        cache_write_per_mtok_micros: 5_000_000,
        cache_read_per_mtok_micros: 200_000,
    }])
}

fn dead_endpoints() -> GoogleEndpoints {
    GoogleEndpoints::under(&url::Url::parse("http://127.0.0.1:9/").unwrap())
}

fn gdrive(store: Store) -> Gdrive {
    let settings = GdriveSettings {
        public_url: url::Url::parse("https://agents.example.com").unwrap(),
        client_id: "cid".into(),
        client_secret: SecretString::new("SECRET-client"),
        api_key: "key".into(),
        project_number: "1".into(),
        link_signing_key: SecretString::new("SECRET-link"),
        master_key: MasterKey::from_bytes(&[7u8; 32]).unwrap(),
        endpoints: dead_endpoints(),
        link_ttl: GdriveSettings::DEFAULT_LINK_TTL,
        max_file_bytes: GdriveSettings::DEFAULT_MAX_FILE_BYTES,
        max_read_chars: GdriveSettings::DEFAULT_MAX_READ_CHARS,
        http_timeout: Duration::from_secs(2),
    };
    Gdrive::new(settings, store).unwrap()
}

fn gcal(store: Store) -> Gcal {
    let settings = GcalSettings {
        public_url: url::Url::parse("https://agents.example.com").unwrap(),
        client_id: "cid".into(),
        client_secret: SecretString::new("SECRET-client"),
        link_signing_key: SecretString::new("SECRET-link"),
        master_key: MasterKey::from_bytes(&[7u8; 32]).unwrap(),
        endpoints: agents_connector_gcal::GoogleEndpoints::under(
            &url::Url::parse("http://127.0.0.1:9/").unwrap(),
        ),
        link_ttl: GcalSettings::DEFAULT_LINK_TTL,
        default_time_zone: "UTC".into(),
        http_timeout: Duration::from_secs(2),
    };
    Gcal::new(settings, store).unwrap()
}

#[derive(Default)]
struct Recorder(Mutex<Vec<RunEvent>>);

impl RunObserver for Recorder {
    fn on_event(&self, event: RunEvent) {
        self.0.lock().unwrap().push(event);
    }
}

#[tokio::test]
async fn drive_tools_are_google_drive() {
    let store = Store::open_in_memory().await.unwrap();
    let tools = gdrive(store).tools();
    assert!(!tools.is_empty());
    for t in &tools {
        assert_eq!(t.category(), ToolCategory::GoogleDrive, "{}", t.name());
    }
}

#[tokio::test]
async fn calendar_tools_are_google_calendar() {
    let store = Store::open_in_memory().await.unwrap();
    let tools = gcal(store).tools();
    assert_eq!(tools.len(), agents_connector_gcal::TOOL_NAMES.len());
    for t in &tools {
        assert_eq!(t.category(), ToolCategory::GoogleCalendar, "{}", t.name());
    }
}

#[test]
fn sandbox_tools_are_command_and_files() {
    let tools = agents_agent_loop::tools::sandbox_tools();
    let mut cats: Vec<_> = tools.iter().map(|t| t.category()).collect();
    cats.sort_by_key(|c| format!("{c:?}"));
    assert_eq!(cats, vec![ToolCategory::Command, ToolCategory::Files]);
}

fn def(slug: &str) -> AgentDefinition {
    AgentDefinition {
        slug: AgentId::new(slug).unwrap(),
        name: slug.into(),
        model: MODEL.into(),
        effort: Effort::Medium,
        network: NetworkMode::None,
        instructions: format!("You are {slug}."),
        connectors: vec![],
        resources: None,
        disabled: false,
    }
}

#[tokio::test]
async fn schedule_tools_are_schedules() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("agents.db")).await.unwrap();
    let a = store.operator().create_tenant("A", "oa").await.unwrap().id;
    let directory = Arc::new(
        AgentDirectory::load(
            store.clone(),
            DirectoryConfig {
                data_dir: dir.path().to_path_buf(),
                default_resources: ResourceLimits::default(),
            },
        )
        .await
        .unwrap(),
    );
    directory.create(a, def("alpha")).await.unwrap();
    let (_shutdown, shutdown_rx) = watch::channel(false);
    let runner = AgentRunner::new(RunnerDeps {
        agent_loop: AgentLoop::new(
            Arc::new(FakeProvider::new()),
            store.clone(),
            pricing(),
            LoopLimits::default(),
        ),
        store: store.clone(),
        directory: directory.clone(),
        quota: Arc::new(QuotaTracker::new(store.clone(), 50_000_000)),
        limiter: Arc::new(RunLimiter::new(store.clone(), 4, 4)),
        sandbox: Arc::new(FakeToolSandbox::new()),
        gdrive_tools: None,
        gcal_tools: None,
        github_tools: None,
        image_generation: None,
        sandbox_tools: agents_agent_loop::tools::sandbox_tools(),
        shutdown: shutdown_rx,
    });
    let scheduler = Scheduler::new(SchedulerDeps {
        store: store.clone(),
        runner,
        channels: Arc::new(SharedChannels::new(vec![Arc::new(FakeChannel::default())])),
        agents: Arc::new(DirectoryAgents(directory.clone())),
        clock: Arc::new(SystemClock),
        gate: Arc::new(AllowAll),
        settings: SchedulerSettings::default(),
    });
    let tooling = ScheduleTooling::new(scheduler, Arc::new(NoProposalCards));
    let tools = tooling.tools(&ChatOrigin {
        requester: "user-1".into(),
        channel_kind: FakeChannel::KIND.into(),
        guild_id: Some("guild-1".into()),
        channel_id: "chan-1".into(),
        thread_id: "thread-1".into(),
        route: agents_core::channel::InboundRoute::Bound,
        requester_name: None,
        source_excerpt: None,
    });
    assert_eq!(tools.len(), SCHEDULE_TOOL_NAMES.len());
    for t in &tools {
        assert_eq!(t.category(), ToolCategory::Schedules, "{}", t.name());
    }
    // The registry agrees by name.
    let names: Vec<String> = tools.iter().map(|t| t.name().to_string()).collect();
    let reg = ToolRegistry::new(tools).unwrap();
    for n in &names {
        assert_eq!(reg.category(n), ToolCategory::Schedules, "{n}");
    }
}

/// Scenario 已知工具: the model uses the Drive connector's read-file tool;
/// the progress event's category is Google Drive (here the agent is not
/// connected, so the step fails, without the error text in any event).
#[tokio::test]
async fn drive_read_file_through_loop_is_google_drive() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("agents.db")).await.unwrap();
    let agent = agent_spec("alpha");
    agents_store::testing::register_test_agents(&store, std::slice::from_ref(&agent))
        .await
        .unwrap();
    let tools = gdrive(store.clone()).tools();
    let read = tools
        .iter()
        .find(|t| t.name().contains("read_file"))
        .expect("a Drive read_file tool")
        .clone();
    let read_name = read.name().to_string();

    let provider = FakeProvider::new();
    provider.push_response(tool_use_response(&[(
        "tu_drive",
        &read_name,
        json!({"file_id": "secret-file-id-777"}),
    )]));
    provider.push_response(text_response("could not read it"));
    let agent_loop = AgentLoop::new(
        Arc::new(provider.clone()),
        store.clone(),
        pricing(),
        LoopLimits {
            run_timeout: Duration::from_secs(30),
            ..LoopLimits::default()
        },
    );
    let rec = Arc::new(Recorder::default());
    let out = agent_loop
        .run(RunInput {
            agent: &agent,
            run_id: RunId::new(),
            conversation: ConversationTarget::Continue {
                channel_kind: "discord".into(),
                conversation_key: "t-drive".into(),
            },
            user_text: "read my file".into(),
            context: MessageContext {
                sent_at: None,
                user_name: Some("tester".into()),
                ..Default::default()
            },
            tools: vec![read],
            sandbox: Arc::new(FakeToolSandbox::new()) as Arc<dyn ToolSandbox>,
            observer: Some(rec.clone()),
            skills: Vec::new(),
            trace: None,
        })
        .await;
    assert!(
        matches!(&out.result, RunResult::Reply { text, .. } if text == "could not read it"),
        "{:?}",
        out.result
    );
    let ev = rec.0.lock().unwrap().clone();
    assert_eq!(ev.first(), Some(&RunEvent::ModelCall { n: 1 }));
    assert_eq!(
        ev.get(1),
        Some(&RunEvent::ToolStarted {
            id: "tu_drive".into(),
            category: ToolCategory::GoogleDrive,
        }),
        "{ev:?}"
    );
    assert!(
        ev.iter()
            .any(|e| matches!(e, RunEvent::ToolFinished { id, .. } if id == "tu_drive")),
        "{ev:?}"
    );
    for e in &ev {
        assert!(!format!("{e:?}").contains("secret-file-id-777"), "{e:?}");
    }
}
