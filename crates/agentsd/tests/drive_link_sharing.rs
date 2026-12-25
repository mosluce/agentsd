//! gdrive-share-link tasks 5.2 and 5.3: the `gdrive_set_link_sharing` chat
//! tool (D5) against the real Drive connector and a mock Google, and the
//! security log (D6). Spec scenarios "公開與取消公開檔案", "透過聊天取消公開
//! 檔案" and "預設公開不逐檔記錄".

#[path = "../../connector-gdrive/tests/common/mod.rs"]
mod gdrive;

use std::sync::Arc;
use std::time::Duration;

use agents_agent_loop::testing::FakeProvider;
use agents_agent_loop::{AgentLoop, LoopLimits, Pricing};
use agents_core::channel::InboundRoute;
use agents_core::config::{PricingEntry, ProviderKind as ConfigProviderKind};
use agents_core::testing::TEST_TENANT_ID;
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_core::tool::{
    DEFAULT_TOOL_EXEC_TIMEOUT, LazySandbox, Tool, ToolCategory, ToolContext, ToolOutput,
};
use agents_core::{AgentSpec, ResourceLimits, RunId, TenantRole};
use agents_store::testing::TestTenantExt as _;
use agents_store::{
    DriveFileSource, SecurityEvent, SecurityEventFilter, SecurityEventKind, SecurityLog,
    SkillChangeVia,
};
use agents_tenancy::{AgentDirectory, DirectoryConfig, QuotaTracker, RunLimiter};
use agentsd::drive_sharing_tools::{DriveSharingTooling, GDRIVE_SET_LINK_SHARING};
use agentsd::runner::{AgentRunner, RunKind, RunnerDeps};
use agentsd::schedule_tools::ChatOrigin;
use axum::http::StatusCode;
use gdrive::{Harness, agent, spec};
use serde_json::{Value, json};
use tokio::sync::watch;

const MEMBER: &str = "4001";
const GROUP: &str = "C00000000000000000000000000000dd4";
const EXCERPT: &str = "TOPSECRET-MSG 把那張圖改成私人";

fn line_guest() -> ChatOrigin {
    ChatOrigin {
        requester: "line:Uguest".into(),
        channel_kind: "line".into(),
        guild_id: None,
        channel_id: GROUP.into(),
        thread_id: GROUP.into(),
        route: InboundRoute::Bound,
        requester_name: Some("訪客".into()),
        source_excerpt: Some(EXCERPT.into()),
    }
}

fn discord_member() -> ChatOrigin {
    ChatOrigin {
        requester: MEMBER.into(),
        channel_kind: "discord".into(),
        guild_id: Some("guild-1".into()),
        channel_id: "chan-1".into(),
        thread_id: "thread-1".into(),
        route: InboundRoute::Bound,
        requester_name: Some("Ken".into()),
        source_excerpt: Some(EXCERPT.into()),
    }
}

struct Rig {
    h: Harness,
    tooling: DriveSharingTooling,
    fake: FakeToolSandbox,
}

impl Rig {
    async fn new() -> Self {
        let h = Harness::start().await;
        h.store
            .tenant(TEST_TENANT_ID)
            .add_member(MEMBER, TenantRole::Admin)
            .await
            .unwrap();
        // Connection events go to the same log as in production, so any
        // event the connector writes would be counted.
        h.gdrive.set_security_log(SecurityLog::new(&h.store));
        h.connect("agent-a", "code-a").await;
        let tooling = DriveSharingTooling::new(h.gdrive.connector(), h.store.clone());
        Self {
            h,
            tooling,
            fake: FakeToolSandbox::new(),
        }
    }

    async fn call(&self, tool: &dyn Tool, input: Value) -> ToolOutput {
        let spec = spec("agent-a");
        let lazy = LazySandbox::new(
            Arc::new(self.fake.clone()),
            spec.clone(),
            RunId::new(),
            DEFAULT_TOOL_EXEC_TIMEOUT,
        );
        let ctx = ToolContext {
            agent: &spec,
            run_id: RunId::new(),
            conversation_id: None,
            sandbox: &lazy,
            max_result_bytes: 100_000,
        };
        tool.call(&ctx, input).await.unwrap()
    }

    async fn set(&self, origin: &ChatOrigin, file_id: &str, shared: bool) -> ToolOutput {
        let tool = self.tooling.tool(origin);
        self.call(
            tool.as_ref(),
            json!({ "file_id": file_id, "shared": shared }),
        )
        .await
    }

    /// Creates a file through `gdrive_create_file`; returns its id.
    async fn create(&self, name: &str) -> String {
        let tools = self.h.gdrive.tools();
        let tool = tools
            .iter()
            .find(|t| t.name() == "gdrive_create_file")
            .unwrap();
        let out = self
            .call(tool.as_ref(), json!({ "name": name, "content": "hello" }))
            .await;
        assert!(!out.is_error, "{}", out.content);
        let v: Value = serde_json::from_str(&out.content).unwrap();
        v["created"]["id"].as_str().unwrap().to_owned()
    }

    async fn link_shared(&self, id: &str) -> bool {
        self.h
            .store
            .drive_file(&agent("agent-a"), id)
            .await
            .unwrap()
            .expect("in the allow-list")
            .link_shared
    }

    async fn events(&self) -> Vec<SecurityEvent> {
        self.h
            .store
            .security_events()
            .query(&SecurityEventFilter {
                limit: Some(1000),
                ..SecurityEventFilter::default()
            })
            .await
            .unwrap()
    }

    async fn sharing_events(&self) -> Vec<SecurityEvent> {
        self.events()
            .await
            .into_iter()
            .filter(|e| {
                matches!(
                    e.kind,
                    SecurityEventKind::DriveFileLinkShared
                        | SecurityEventKind::DriveFileLinkUnshared
                )
            })
            .collect()
    }
}

/// Spec "透過聊天取消公開檔案": a LINE group guest (not a member) unshares a
/// file; the tool is not refused, Google gets the delete, the record says
/// who (`line:<id>`), the tenant, agent, file id and channel kind, and
/// never the message.
#[tokio::test]
async fn line_guest_can_unshare_and_is_recorded_by_line_id() {
    let rig = Rig::new().await;
    let id = rig.create("cat.png").await;
    assert!(rig.link_shared(&id).await, "shared by default");
    assert!(rig.h.mock.link_shared(&id));

    let out = rig.set(&line_guest(), &id, false).await;
    assert!(!out.is_error, "{}", out.content);
    let v: Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(v["id"], json!(id));
    assert_eq!(v["sharing"], json!("private"));
    assert!(v["link"].as_str().unwrap().contains(&id));
    assert!(!rig.h.mock.link_shared(&id), "Google permission removed");
    assert!(!rig.link_shared(&id).await);

    let events = rig.sharing_events().await;
    assert_eq!(events.len(), 1, "{events:?}");
    let e = &events[0];
    assert_eq!(e.kind, SecurityEventKind::DriveFileLinkUnshared);
    assert_eq!(e.tenant, Some(TEST_TENANT_ID));
    assert_eq!(e.actor_user_id.as_deref(), Some("line:Uguest"));
    assert_eq!(e.subject.as_deref(), Some(id.as_str()));
    assert_eq!(e.client_ip, None);
    assert_eq!(e.detail.agent.as_deref(), Some("agent-a"));
    assert_eq!(e.detail.channel_kind.as_deref(), Some("line"));
    assert_eq!(e.detail.skill_via, Some(SkillChangeVia::Chat));
    let all = format!("{:?}", rig.events().await);
    assert!(!all.contains("TOPSECRET"), "no message text in the log");
    assert!(!all.contains("cat.png"), "no file name in the log");
}

/// A member shares a file back; the record's actor is their user id.
#[tokio::test]
async fn member_can_share_and_is_recorded_by_user_id() {
    let rig = Rig::new().await;
    let id = rig.create("report.txt").await;
    let out = rig.set(&discord_member(), &id, false).await;
    assert!(!out.is_error, "{}", out.content);
    let out = rig.set(&discord_member(), &id, true).await;
    assert!(!out.is_error, "{}", out.content);
    let v: Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(v["sharing"], json!("anyone_with_link"));
    assert!(v.get("sharing_note").is_none());
    assert!(rig.h.mock.link_shared(&id));
    assert!(rig.link_shared(&id).await);

    let mut events = rig.sharing_events().await;
    events.sort_by_key(|e| e.id);
    let kinds: Vec<_> = events.iter().map(|e| e.kind).collect();
    assert_eq!(
        kinds,
        [
            SecurityEventKind::DriveFileLinkUnshared,
            SecurityEventKind::DriveFileLinkShared
        ]
    );
    for e in &events {
        assert_eq!(e.actor_user_id.as_deref(), Some(MEMBER));
        assert_eq!(e.tenant, Some(TEST_TENANT_ID));
        assert_eq!(e.detail.channel_kind.as_deref(), Some("discord"));
        assert_eq!(e.subject.as_deref(), Some(id.as_str()));
    }
}

/// Spec "公開使用者選取的檔案" and errors in general: no Google permission
/// request and no security event.
#[tokio::test]
async fn errors_change_nothing_and_record_nothing() {
    let rig = Rig::new().await;
    rig.h.mock.add_file("picked-1", "Picked", "text/plain", "x");
    rig.h
        .store
        .add_drive_file(
            &agent("agent-a"),
            "picked-1",
            "Picked",
            "text/plain",
            DriveFileSource::Picked,
        )
        .await
        .unwrap();
    rig.h.mock.clear_requests();
    for (id, needle) in [
        ("picked-1", "only files this agent created"),
        ("stranger", "not in this agent's accessible files"),
    ] {
        for shared in [true, false] {
            let out = rig.set(&line_guest(), id, shared).await;
            assert!(out.is_error, "{id}");
            assert!(out.content.contains(needle), "{id}: {}", out.content);
        }
    }
    // Bad input.
    let tool = rig.tooling.tool(&line_guest());
    let out = rig.call(tool.as_ref(), json!({ "file_id": "x" })).await;
    assert!(out.is_error);
    assert!(rig.h.mock.permission_requests().is_empty());

    // Sharing refused by the organization: an error naming the policy.
    let id = rig.create("doc.txt").await;
    let out = rig.set(&discord_member(), &id, false).await;
    assert!(!out.is_error, "{}", out.content);
    let before = rig.sharing_events().await.len();
    rig.h.mock.set_share_failure(
        StatusCode::FORBIDDEN,
        "publishOutNotPermitted",
        "Sharing outside of the domain is not permitted",
    );
    let out = rig.set(&discord_member(), &id, true).await;
    assert!(out.is_error, "{}", out.content);
    assert!(
        out.content.contains("organization's sharing policy"),
        "{}",
        out.content
    );
    assert!(!rig.link_shared(&id).await);
    // Unsharing that fails at Google.
    rig.h.mock.set_unshare_failure(
        StatusCode::INTERNAL_SERVER_ERROR,
        "backendError",
        "Backend Error",
    );
    let other_id = rig.create("other.txt").await;
    let out = rig.set(&discord_member(), &other_id, false).await;
    assert!(out.is_error, "{}", out.content);
    assert!(
        out.content.contains("may still be shared"),
        "{}",
        out.content
    );
    assert_eq!(
        rig.sharing_events().await.len(),
        before,
        "no event on error"
    );
}

/// Task 5.3 / spec "預設公開不逐檔記錄": files shared by default leave the
/// security log as it was.
#[tokio::test]
async fn default_sharing_writes_no_security_event() {
    let rig = Rig::new().await;
    // Let the connection event land first (written in the background).
    tokio::time::sleep(Duration::from_millis(100)).await;
    let before = rig.events().await.len();
    let a = rig.create("one.png").await;
    let b = rig.create("two.png").await;
    assert!(rig.link_shared(&a).await && rig.link_shared(&b).await);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(rig.events().await.len(), before);
}

/// The tool definition: Drive category, the two inputs, and what it says
/// about created vs picked files and default sharing.
#[tokio::test]
async fn tool_definition() {
    let rig = Rig::new().await;
    let tool = rig.tooling.tool(&line_guest());
    assert_eq!(tool.name(), GDRIVE_SET_LINK_SHARING);
    assert_eq!(tool.category(), ToolCategory::GoogleDrive);
    let def = tool.definition();
    assert_eq!(def["name"], json!(GDRIVE_SET_LINK_SHARING));
    let desc = def["description"].as_str().unwrap();
    for needle in ["you created", "picked", "default sharing"] {
        assert!(desc.contains(needle), "{needle}: {desc}");
    }
    assert_eq!(
        def["input_schema"]["required"],
        json!(["file_id", "shared"])
    );
}

fn pricing() -> Pricing {
    Pricing::new(vec![PricingEntry {
        provider: ConfigProviderKind::Anthropic,
        model: "claude-opus-5-5".into(),
        input_per_mtok_micros: 1,
        output_per_mtok_micros: 1,
        cache_write_per_mtok_micros: 1,
        cache_read_per_mtok_micros: 1,
    }])
}

/// Registration (D5): chat runs of an agent with Drive get the tool once
/// the platform's Drive connector is wired; agents without Drive and
/// scheduled runs never do.
#[tokio::test]
async fn offered_only_to_chat_runs_of_agents_with_drive() {
    let rig = Rig::new().await;
    let dir = tempfile::tempdir().unwrap();
    let store = rig.h.store.clone();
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
    let (_shutdown, shutdown_rx) = watch::channel(false);
    let runner = AgentRunner::new(RunnerDeps {
        agent_loop: AgentLoop::new(
            Arc::new(FakeProvider::new()),
            store.clone(),
            pricing(),
            LoopLimits::default(),
        ),
        store: store.clone(),
        directory,
        quota: Arc::new(QuotaTracker::new(store.clone(), 50_000_000)),
        limiter: Arc::new(RunLimiter::new(store.clone(), 4, 4)),
        sandbox: Arc::new(FakeToolSandbox::new()),
        gdrive_tools: Some(rig.h.gdrive.tools()),
        gcal_tools: None,
        github_tools: None,
        image_generation: None,
        sandbox_tools: agents_agent_loop::tools::sandbox_tools(),
        shutdown: shutdown_rx,
    });
    let names = |spec: AgentSpec, kind: RunKind| {
        let runner = runner.clone();
        async move {
            runner
                .tools_for(&spec, &kind)
                .await
                .iter()
                .map(|t| t.name().to_owned())
                .collect::<Vec<_>>()
        }
    };
    let chat = RunKind::Chat(line_guest());
    // Not wired yet: not offered.
    assert!(
        !names(spec("agent-a"), chat.clone())
            .await
            .contains(&GDRIVE_SET_LINK_SHARING.to_owned())
    );
    runner.enable_drive_link_sharing(rig.h.gdrive.connector());
    let with_drive = names(spec("agent-a"), chat.clone()).await;
    assert_eq!(
        with_drive
            .iter()
            .filter(|n| *n == GDRIVE_SET_LINK_SHARING)
            .count(),
        1,
        "{with_drive:?}"
    );
    assert!(with_drive.contains(&"gdrive_create_file".to_owned()));
    let without_drive = names(spec("agent-x"), chat).await;
    assert!(!without_drive.contains(&GDRIVE_SET_LINK_SHARING.to_owned()));
    let scheduled = names(spec("agent-a"), RunKind::Scheduled).await;
    assert!(!scheduled.contains(&GDRIVE_SET_LINK_SHARING.to_owned()));
    assert!(scheduled.contains(&"gdrive_create_file".to_owned()));
}
