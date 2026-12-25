//! discord-markdown-tables task 2.3: a Discord conversation's model request
//! carries the Discord output-format hint (design D2); other channel kinds
//! do not.

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::sync::Arc;

use agents_agent_loop::testing::{FakeProvider, text_response};
use agents_core::channel::{
    ChannelAdapter, ChannelError, ConversationRef, InboundHandler, InboundMessage, OutboundMessage,
    OutboundTarget, SharedChannels,
};
use agents_core::config::Config;
use agents_core::testing::{FakeChannel, TEST_TENANT_ID};
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_scheduler::ManualClock;
use agents_store::Store;
use agentsd::app::{AssemblyDeps, assemble};
use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use common::{agent_toml, id, message};
use tokio::sync::watch;

/// A fake channel that reports the given kind.
struct KindChannel {
    kind: &'static str,
    inner: Arc<FakeChannel>,
}

#[async_trait]
impl ChannelAdapter for KindChannel {
    fn kind(&self) -> &'static str {
        self.kind
    }

    async fn run(&self, handler: Arc<dyn InboundHandler>) -> Result<(), ChannelError> {
        self.inner.run(handler).await
    }

    async fn indicate_working(&self, conversation: &ConversationRef) -> Result<(), ChannelError> {
        self.inner.indicate_working(conversation).await
    }

    async fn send(
        &self,
        target: OutboundTarget,
        msg: OutboundMessage,
    ) -> Result<ConversationRef, ChannelError> {
        self.inner.send(target, msg).await
    }
}

/// Runs one message on a channel of `kind`; returns the system text sent to
/// the model.
async fn system_for(kind: &'static str) -> String {
    let dir = tempfile::tempdir().unwrap();
    let agents = agent_toml("agent-a", "");
    let text = common::config_text(dir.path(), "", &agents);
    let path = dir.path().join("agents.toml");
    std::fs::write(&path, &text).unwrap();
    let mut config = Config::load(&path).unwrap();
    config.tenants.default_max_concurrent_runs = config.limits.max_concurrent_runs as u32;
    let store = Store::open(config.database_path()).await.unwrap();
    common::agents_toml::create(&store, &agents, &config.data_dir, config.limits.resources).await;
    let provider = FakeProvider::new();
    provider.push_response(text_response("ok"));
    let channel = Arc::new(KindChannel {
        kind,
        inner: Arc::new(FakeChannel::default()),
    });
    let clock = Arc::new(ManualClock::new(
        Utc.with_ymd_and_hms(2026, 11, 1, 8, 0, 0).unwrap(),
    ));
    let (_cancel, cancel_rx) = watch::channel(false);
    let assembly = assemble(AssemblyDeps {
        store: store.clone(),
        resolver: agentsd::app::platform_resolver(Arc::new(provider.clone())),
        sandbox: Arc::new(FakeToolSandbox::new()),
        gdrive_tools: None,
        gcal_tools: None,
        github_tools: None,
        image_generation: None,
        drive: None,
        calendar: None,
        bots: None,
        channels: Some(Arc::new(SharedChannels::new(vec![channel]))),
        limits: config.limits.clone(),
        tenants: config.tenants.clone(),
        data_dir: config.data_dir.clone(),
        pricing: config.platform_pricing(),
        platform_model: None,
        cancel_runs: cancel_rx,
        clock,
        http: reqwest::Client::new(),
        line: None,
        context_editing: None,
        compaction: None,
    })
    .await
    .unwrap();
    store
        .bind_channel(kind, "chan", &id("agent-a"), "admin")
        .await
        .unwrap();
    let mut msg: InboundMessage = message("chan", "t", "hello");
    msg.conversation.channel_kind = kind.into();
    msg.source.channel_kind = kind.into();
    assembly.chat.handle_for(TEST_TENANT_ID, msg).await;
    let reqs = provider.requests();
    assert_eq!(reqs.len(), 1);
    serde_json::to_string(&reqs[0].system).unwrap()
}

#[tokio::test]
async fn discord_conversation_system_has_the_format_hint() {
    let system = system_for(agents_channel_discord::KIND).await;
    assert!(system.contains("# Output format"), "{system}");
    assert!(
        system.contains("does not render Markdown tables"),
        "{system}"
    );
}

#[tokio::test]
async fn other_channel_kinds_get_no_format_hint() {
    let system = system_for("fake").await;
    assert!(!system.contains("# Output format"), "{system}");
}
