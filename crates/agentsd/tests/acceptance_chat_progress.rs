//! Acceptance tests (blind) for discord-progress-feedback tasks 4.3 / 4.4:
//! the chat path marks the triggering message with a run status and shows a
//! progress message per the agent's progress display setting.
//!
//! Spec: openspec/changes/discord-progress-feedback/specs/discord-channel
//! ("處理狀態 reaction", "執行進度訊息", "進度訊息完成後的處理") and
//! specs/agent-management (progress display setting).

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_agent_loop::testing::{FakeProvider, text_response, tool_use_response};
use agents_core::ProgressDisplay;
use agents_core::channel::{
    ChannelAdapter, ChannelError, ConversationRef, InboundHandler, InboundMessage, MessageRef,
    OutboundMessage, OutboundTarget, RunStatus, SharedChannels,
};
use agents_core::config::Config;
use agents_core::testing::{FakeChannel, ProgressOp, TEST_TENANT_ID};
use agents_core::testing_tool_sandbox::FakeToolSandbox;
use agents_model::{CreateOutcome, MessagesRequest, ModelProvider, ProviderError, ProviderKind};
use agents_scheduler::{ManualClock, NewScheduleRequest};
use agents_store::Store;
use agentsd::app::{Assembly, AssemblyDeps, assemble};
use agentsd::progress::ProgressConfig;
use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use common::{agent_toml, id, message};
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::{Semaphore, watch};

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

/// A model provider that waits for a permit before every call (then answers
/// from the scripted [`FakeProvider`]).
struct GatedProvider {
    inner: FakeProvider,
    gate: Arc<Semaphore>,
    entered: Arc<AtomicUsize>,
}

#[async_trait]
impl ModelProvider for GatedProvider {
    fn kind(&self) -> ProviderKind {
        self.inner.kind()
    }

    async fn create(&self, req: &MessagesRequest) -> CreateOutcome {
        self.entered.fetch_add(1, Ordering::SeqCst);
        self.gate.acquire().await.unwrap().forget();
        self.inner.create(req).await
    }
}

/// Wraps the fake channel and records every operation in one ordered log.
struct LogChannel {
    inner: Arc<FakeChannel>,
    log: Arc<Mutex<Vec<String>>>,
}

impl LogChannel {
    fn push(&self, s: String) {
        self.log.lock().unwrap().push(s);
    }
}

#[async_trait]
impl ChannelAdapter for LogChannel {
    fn kind(&self) -> &'static str {
        self.inner.kind()
    }

    async fn run(&self, handler: Arc<dyn InboundHandler>) -> Result<(), ChannelError> {
        self.inner.run(handler).await
    }

    async fn send(
        &self,
        target: OutboundTarget,
        msg: OutboundMessage,
    ) -> Result<ConversationRef, ChannelError> {
        self.push(format!("send:{}", msg.text));
        self.inner.send(target, msg).await
    }

    async fn indicate_working(&self, conversation: &ConversationRef) -> Result<(), ChannelError> {
        self.inner.indicate_working(conversation).await
    }

    async fn set_status(&self, msg: &MessageRef, status: RunStatus) -> Result<(), ChannelError> {
        self.push(format!("status:{}:{:?}", msg.message_id, status));
        self.inner.set_status(msg, status).await
    }

    async fn post_progress(
        &self,
        conversation: &ConversationRef,
        text: &str,
    ) -> Result<Option<String>, ChannelError> {
        let r = self.inner.post_progress(conversation, text).await;
        let id = match &r {
            Ok(Some(id)) => id.clone(),
            _ => "-".into(),
        };
        self.push(format!("post:{id}"));
        r
    }

    async fn edit_progress(
        &self,
        conversation: &ConversationRef,
        id: &str,
        text: &str,
    ) -> Result<(), ChannelError> {
        self.push(format!("edit:{id}"));
        self.inner.edit_progress(conversation, id, text).await
    }

    async fn delete_progress(
        &self,
        conversation: &ConversationRef,
        id: &str,
    ) -> Result<(), ChannelError> {
        self.push(format!("delete:{id}"));
        self.inner.delete_progress(conversation, id).await
    }
}

struct P {
    _dir: TempDir,
    store: Store,
    fake: FakeProvider,
    gate: Arc<Semaphore>,
    entered: Arc<AtomicUsize>,
    channel: Arc<FakeChannel>,
    sandbox: Arc<FakeToolSandbox>,
    log: Arc<Mutex<Vec<String>>>,
    _cancel: watch::Sender<bool>,
    assembly: Assembly,
}

const MAX_MODEL_CALLS: u32 = 3;

impl P {
    async fn new() -> Self {
        Self::with_agents(&format!(
            "{}{}",
            agent_toml("agent-a", ""),
            agent_toml("agent-off", "disabled = true")
        ))
        .await
    }

    async fn with_agents(agents: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let text = common::config_text(dir.path(), "", agents);
        let path = dir.path().join("agents.toml");
        std::fs::write(&path, &text).unwrap();
        let mut config = Config::load(&path).unwrap();
        config.tenants.default_max_concurrent_runs = config.limits.max_concurrent_runs as u32;
        config.limits.max_model_calls = MAX_MODEL_CALLS;
        let store = Store::open(config.database_path()).await.unwrap();
        common::agents_toml::create(&store, agents, &config.data_dir, config.limits.resources)
            .await;
        let fake = FakeProvider::new();
        let gate = Arc::new(Semaphore::new(0));
        let entered = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(GatedProvider {
            inner: fake.clone(),
            gate: gate.clone(),
            entered: entered.clone(),
        });
        let channel = Arc::new(FakeChannel::default());
        let log = Arc::new(Mutex::new(Vec::new()));
        let logged: Arc<dyn ChannelAdapter> = Arc::new(LogChannel {
            inner: channel.clone(),
            log: log.clone(),
        });
        let sandbox = Arc::new(FakeToolSandbox::new());
        let clock = Arc::new(ManualClock::new(
            Utc.with_ymd_and_hms(2026, 11, 1, 8, 0, 0).unwrap(),
        ));
        let (cancel, cancel_rx) = watch::channel(false);
        let assembly = assemble(AssemblyDeps {
            store: store.clone(),
            resolver: agentsd::app::platform_resolver(provider),
            sandbox: sandbox.clone(),
            gdrive_tools: None,
            gcal_tools: None,
            github_tools: None,
            image_generation: None,
            drive: None,
            calendar: None,
            bots: None,
            channels: Some(Arc::new(SharedChannels::new(vec![logged]))),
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
        Self {
            _dir: dir,
            store,
            fake,
            gate,
            entered,
            channel,
            sandbox,
            log,
            _cancel: cancel,
            assembly,
        }
    }

    fn open_gate(&self) {
        self.gate.add_permits(10_000);
    }

    fn release(&self, n: usize) {
        self.gate.add_permits(n);
    }

    async fn bind(&self, channel: &str, agent: &str) {
        self.store
            .bind_channel(FakeChannel::KIND, channel, &id(agent), "admin")
            .await
            .unwrap();
    }

    async fn set_display(&self, agent: &str, display: ProgressDisplay) {
        let key = self
            .store
            .tenant(TEST_TENANT_ID)
            .agent_by_slug(&id(agent))
            .await
            .unwrap()
            .key();
        assert!(
            self.store
                .tenant(TEST_TENANT_ID)
                .set_progress_display(key, display)
                .await
                .unwrap()
        );
    }

    fn fast_progress(&self) {
        self.assembly.chat.set_progress_config(ProgressConfig {
            delay: Duration::from_millis(50),
            min_edit: Duration::from_millis(20),
            idle_refresh: Duration::from_secs(10),
            finish_timeout: Duration::from_secs(2),
        });
    }

    fn spawn(&self, msg: InboundMessage) -> tokio::task::JoinHandle<()> {
        let chat = self.assembly.chat.clone();
        tokio::spawn(async move { chat.handle_for(TEST_TENANT_ID, msg).await })
    }

    async fn handle(&self, msg: InboundMessage) {
        self.assembly.chat.handle_for(TEST_TENANT_ID, msg).await;
    }

    fn statuses(&self) -> Vec<(MessageRef, RunStatus)> {
        self.channel.statuses.lock().unwrap().clone()
    }

    fn statuses_of(&self, m: &MessageRef) -> Vec<RunStatus> {
        self.statuses()
            .into_iter()
            .filter(|(r, _)| r == m)
            .map(|(_, s)| s)
            .collect()
    }

    fn ops(&self) -> Vec<ProgressOp> {
        self.channel.progress.lock().unwrap().clone()
    }

    fn sent(&self) -> Vec<String> {
        self.channel
            .sent
            .lock()
            .unwrap()
            .iter()
            .map(|(_, m)| m.text.clone())
            .collect()
    }

    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    fn pos(&self, entry: &str) -> usize {
        let log = self.log();
        log.iter()
            .position(|e| e == entry)
            .unwrap_or_else(|| panic!("{entry} not in log: {log:#?}"))
    }

    fn entered(&self) -> usize {
        self.entered.load(Ordering::SeqCst)
    }
}

async fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !cond() {
        if tokio::time::Instant::now() > deadline {
            panic!("timed out waiting for: {what}");
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn bash_call(id: &str) -> agents_model::MessagesResponse {
    tool_use_response(&[(id, "bash", json!({"command": "echo hi"}))])
}

fn op_id(op: &ProgressOp) -> &str {
    match op {
        ProgressOp::Post { id, .. }
        | ProgressOp::Edit { id, .. }
        | ProgressOp::Delete { id, .. } => id,
    }
}

fn op_text(op: &ProgressOp) -> Option<&str> {
    match op {
        ProgressOp::Post { text, .. } | ProgressOp::Edit { text, .. } => Some(text),
        ProgressOp::Delete { .. } => None,
    }
}

/// Runs a message whose run takes one tool call and then blocks on the
/// second model call until the progress message is posted (and has time for
/// an edit); returns the message.
async fn long_tool_run(p: &P, final_outcome: impl FnOnce(&FakeProvider)) -> InboundMessage {
    p.sandbox.push_output(0, "hi\n");
    p.fake.push_response(bash_call("c1"));
    final_outcome(&p.fake);
    let msg = message("chan", "t", "do the long thing");
    p.release(1); // first model call goes through
    let h = p.spawn(msg.clone());
    wait_until("second model call", || p.entered() >= 2).await;
    wait_until("progress posted", || {
        p.ops().iter().any(|o| matches!(o, ProgressOp::Post { .. }))
    })
    .await;
    // Room for an edit showing the finished tool.
    tokio::time::sleep(Duration::from_millis(150)).await;
    p.release(1);
    tokio::time::timeout(Duration::from_secs(10), h)
        .await
        .expect("run finished")
        .unwrap();
    msg
}

// ---------------------------------------------------------------------------
// 1. Successful run
// ---------------------------------------------------------------------------

#[tokio::test]
async fn successful_run_marks_working_then_done_and_replies() {
    let p = P::new().await;
    p.open_gate();
    p.bind("chan", "agent-a").await;
    p.fake.push_response(text_response("Hello!"));
    let msg = message("chan", "t1", "hi");
    p.handle(msg.clone()).await;

    assert_eq!(p.sent(), vec!["Hello!".to_string()]);
    let all = p.statuses();
    assert_eq!(
        all,
        vec![
            (msg.source.clone(), RunStatus::Working),
            (msg.source.clone(), RunStatus::Done)
        ],
        "statuses must be set on the message's source"
    );
    let working = p.pos(&format!("status:{}:Working", msg.message_id));
    let reply = p.pos("send:Hello!");
    let done = p.pos(&format!("status:{}:Done", msg.message_id));
    assert!(working < reply, "Working before the reply: {:#?}", p.log());
    assert!(reply < done, "Done after the reply: {:#?}", p.log());
}

#[tokio::test]
async fn working_is_set_before_the_model_is_called() {
    let p = P::new().await;
    p.bind("chan", "agent-a").await;
    p.fake.push_response(text_response("ok"));
    let msg = message("chan", "t1", "hi");
    let h = p.spawn(msg.clone());
    wait_until("model called", || p.entered() >= 1).await;
    assert_eq!(p.statuses_of(&msg.source), vec![RunStatus::Working]);
    assert!(p.sent().is_empty());
    p.release(1);
    h.await.unwrap();
    assert_eq!(
        p.statuses_of(&msg.source),
        vec![RunStatus::Working, RunStatus::Done]
    );
}

#[tokio::test]
async fn empty_reply_counts_as_success() {
    let p = P::new().await;
    p.open_gate();
    p.bind("chan", "agent-a").await;
    p.fake.push_response(text_response(""));
    let msg = message("chan", "t1", "hi");
    p.handle(msg.clone()).await;
    assert_eq!(p.sent().len(), 1);
    assert_eq!(
        p.statuses_of(&msg.source),
        vec![RunStatus::Working, RunStatus::Done]
    );
}

// ---------------------------------------------------------------------------
// 2. Failing runs
// ---------------------------------------------------------------------------

#[tokio::test]
async fn provider_error_marks_failed_and_still_replies() {
    let p = P::new().await;
    p.open_gate();
    p.bind("chan", "agent-a").await;
    p.fake
        .push_error(ProviderError::Other("boom".into()), vec![]);
    let msg = message("chan", "t1", "hi");
    p.handle(msg.clone()).await;

    let sent = p.sent();
    assert_eq!(sent.len(), 1, "the error text is sent: {sent:?}");
    assert!(!sent[0].trim().is_empty());
    assert_eq!(
        p.statuses_of(&msg.source),
        vec![RunStatus::Working, RunStatus::Failed]
    );
    assert!(
        p.pos(&format!("send:{}", sent[0])) < p.pos(&format!("status:{}:Failed", msg.message_id))
    );
}

#[tokio::test]
async fn quota_error_marks_failed() {
    let p = P::new().await;
    p.open_gate();
    p.bind("chan", "agent-a").await;
    p.fake.push_error(
        ProviderError::QuotaExhausted("credit balance is too low".into()),
        vec![],
    );
    let msg = message("chan", "t1", "hi");
    p.handle(msg.clone()).await;
    assert_eq!(
        p.sent(),
        vec![agentsd::messages::QUOTA_EXHAUSTED.to_string()]
    );
    assert_eq!(
        p.statuses_of(&msg.source),
        vec![RunStatus::Working, RunStatus::Failed]
    );
}

#[tokio::test]
async fn step_limit_marks_failed_and_says_so() {
    let p = P::new().await;
    p.open_gate();
    p.bind("chan", "agent-a").await;
    for i in 0..(MAX_MODEL_CALLS + 2) {
        p.sandbox.push_output(0, "ok");
        p.fake.push_response(bash_call(&format!("s{i}")));
    }
    let msg = message("chan", "t1", "loop forever");
    p.handle(msg.clone()).await;
    let sent = p.sent();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(
        sent[0].contains("step limit"),
        "step limit text is sent: {sent:?}"
    );
    assert_eq!(
        p.statuses_of(&msg.source),
        vec![RunStatus::Working, RunStatus::Failed]
    );
}

// ---------------------------------------------------------------------------
// 3. Messages not handed to an agent
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unbound_channel_sets_no_status() {
    let p = P::new().await;
    p.open_gate();
    p.handle(message("nowhere", "t", "hi")).await;
    assert_eq!(p.sent(), vec![agentsd::messages::NOT_BOUND.to_string()]);
    assert!(p.statuses().is_empty(), "{:?}", p.statuses());
    assert!(p.ops().is_empty());
    assert_eq!(p.entered(), 0);
}

#[tokio::test]
async fn disabled_agent_sets_no_status() {
    let p = P::new().await;
    p.open_gate();
    p.bind("chan", "agent-off").await;
    p.handle(message("chan", "t", "hi")).await;
    assert_eq!(
        p.sent(),
        vec![agentsd::messages::agent_disabled(&id("agent-off"))]
    );
    assert!(p.statuses().is_empty(), "{:?}", p.statuses());
    assert!(p.ops().is_empty());
    assert_eq!(p.entered(), 0);
}

/// inbound-ingress-split 6.6: a message that still reaches the chat path
/// after shutdown began is dropped without any reply or status.
#[tokio::test]
async fn shutting_down_sends_nothing_and_sets_no_status() {
    let p = P::new().await;
    p.open_gate();
    p.bind("chan", "agent-a").await;
    p.assembly.chat.stop_accepting();
    p.handle(message("chan", "t", "hi")).await;
    assert!(p.sent().is_empty(), "{:?}", p.sent());
    assert!(p.statuses().is_empty(), "{:?}", p.statuses());
    assert!(p.ops().is_empty());
}

// ---------------------------------------------------------------------------
// 4. Missing reaction permission
// ---------------------------------------------------------------------------

#[tokio::test]
async fn failing_set_status_still_replies() {
    let p = P::new().await;
    p.open_gate();
    p.bind("chan", "agent-a").await;
    p.channel.fail_status(Some("Missing Permissions"));
    p.fake.push_response(text_response("still here"));
    let msg = message("chan", "t1", "hi");
    p.handle(msg.clone()).await;
    assert_eq!(p.sent(), vec!["still here".to_string()]);
    // Both were attempted (best effort).
    assert_eq!(
        p.statuses_of(&msg.source),
        vec![RunStatus::Working, RunStatus::Done]
    );
}

#[tokio::test]
async fn failing_set_status_on_failed_run_still_replies() {
    let p = P::new().await;
    p.open_gate();
    p.bind("chan", "agent-a").await;
    p.channel.fail_status(Some("Missing Permissions"));
    p.fake
        .push_error(ProviderError::Other("boom".into()), vec![]);
    p.handle(message("chan", "t1", "hi")).await;
    assert_eq!(p.sent().len(), 1);
}

// ---------------------------------------------------------------------------
// 5. Queued message
// ---------------------------------------------------------------------------

#[tokio::test]
async fn queued_message_is_working_while_waiting_and_done_after_its_own_run() {
    let p = P::new().await;
    p.bind("chan", "agent-a").await;
    p.fake.push_response(text_response("first answer"));
    p.fake.push_response(text_response("second answer"));
    let m1 = message("chan", "t", "first");
    let m2 = message("chan", "t", "second");

    let h1 = p.spawn(m1.clone());
    wait_until("first run calls the model", || p.entered() >= 1).await;
    let h2 = p.spawn(m2.clone());
    wait_until("second message marked working", || {
        p.statuses_of(&m2.source) == vec![RunStatus::Working]
    })
    .await;
    // The first run is still blocked.
    assert_eq!(p.statuses_of(&m1.source), vec![RunStatus::Working]);
    assert!(p.sent().is_empty());
    // Give the second message time to (wrongly) start its own run.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(p.entered(), 1, "the second run waits for the first");

    p.release(1);
    wait_until("first run done", || {
        p.statuses_of(&m1.source) == vec![RunStatus::Working, RunStatus::Done]
    })
    .await;
    h1.await.unwrap();
    wait_until("second run calls the model", || p.entered() >= 2).await;
    assert_eq!(p.sent(), vec!["first answer".to_string()]);
    assert_eq!(
        p.statuses_of(&m2.source),
        vec![RunStatus::Working],
        "still working during its own run"
    );

    p.release(1);
    h2.await.unwrap();
    assert_eq!(
        p.sent(),
        vec!["first answer".to_string(), "second answer".to_string()]
    );
    assert_eq!(
        p.statuses_of(&m2.source),
        vec![RunStatus::Working, RunStatus::Done]
    );
    // Done of the second only after its reply.
    assert!(
        p.pos("send:second answer") < p.pos(&format!("status:{}:Done", m2.message_id)),
        "{:#?}",
        p.log()
    );
    assert!(
        p.pos(&format!("status:{}:Done", m1.message_id))
            < p.pos(&format!("status:{}:Done", m2.message_id))
    );
}

// ---------------------------------------------------------------------------
// 6.-9. Progress message
// ---------------------------------------------------------------------------

#[tokio::test]
async fn progress_off_posts_nothing_even_for_long_runs() {
    let p = P::new().await;
    p.bind("chan", "agent-a").await;
    p.set_display("agent-a", ProgressDisplay::Off).await;
    p.fast_progress();
    p.sandbox.push_output(0, "hi\n");
    p.fake.push_response(bash_call("c1"));
    p.fake.push_response(text_response("final"));
    let msg = message("chan", "t", "long");
    p.release(1);
    let h = p.spawn(msg.clone());
    wait_until("second model call", || p.entered() >= 2).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    p.release(1);
    h.await.unwrap();
    assert!(p.ops().is_empty(), "{:#?}", p.ops());
    assert_eq!(p.sent(), vec!["final".to_string()]);
    assert_eq!(
        p.statuses_of(&msg.source),
        vec![RunStatus::Working, RunStatus::Done]
    );
}

/// Checks the ops all target one progress message in the message's thread
/// and returns its id.
fn single_progress_message(p: &P, msg: &InboundMessage) -> String {
    let ops = p.ops();
    assert!(!ops.is_empty(), "a progress message was posted");
    let ProgressOp::Post {
        id, conversation, ..
    } = &ops[0]
    else {
        panic!("first op must be a Post: {ops:#?}");
    };
    assert_eq!(conversation, &msg.conversation);
    assert_eq!(
        ops.iter()
            .filter(|o| matches!(o, ProgressOp::Post { .. }))
            .count(),
        1,
        "one progress message per run: {ops:#?}"
    );
    for op in &ops {
        assert_eq!(op_id(op), id, "{ops:#?}");
    }
    id.clone()
}

#[tokio::test]
async fn default_delete_posts_progress_then_deletes_after_the_reply() {
    let p = P::new().await;
    p.bind("chan", "agent-a").await;
    // No explicit setting: the default is delete.
    p.fast_progress();
    let msg = long_tool_run(&p, |f| f.push_response(text_response("final answer"))).await;

    let id = single_progress_message(&p, &msg);
    let ops = p.ops();
    assert!(
        matches!(ops.last(), Some(ProgressOp::Delete { .. })),
        "{ops:#?}"
    );
    assert_eq!(
        ops.iter()
            .filter(|o| matches!(o, ProgressOp::Delete { .. }))
            .count(),
        1
    );
    assert!(
        ops.iter()
            .filter_map(op_text)
            .any(|t| t.contains("Running a command")),
        "the tool step is shown: {ops:#?}"
    );
    // The reply is a normal message; the progress message is deleted after it.
    assert_eq!(p.sent(), vec!["final answer".to_string()]);
    assert!(
        p.pos("send:final answer") < p.pos(&format!("delete:{id}")),
        "{:#?}",
        p.log()
    );
    assert!(p.pos(&format!("post:{id}")) < p.pos("send:final answer"));
    assert_eq!(
        p.statuses_of(&msg.source),
        vec![RunStatus::Working, RunStatus::Done]
    );
}

#[tokio::test]
async fn keep_setting_keeps_the_progress_message() {
    let p = P::new().await;
    p.bind("chan", "agent-a").await;
    p.set_display("agent-a", ProgressDisplay::Keep).await;
    p.fast_progress();
    let msg = long_tool_run(&p, |f| f.push_response(text_response("final answer"))).await;

    single_progress_message(&p, &msg);
    let ops = p.ops();
    assert!(
        !ops.iter().any(|o| matches!(o, ProgressOp::Delete { .. })),
        "{ops:#?}"
    );
    let Some(ProgressOp::Edit { text, .. }) = ops.last() else {
        panic!("final op is an edit: {ops:#?}");
    };
    assert!(text.contains("Done"), "{text}");
    assert!(
        text.contains("Running a command"),
        "keeps the steps: {text}"
    );
    assert_eq!(p.sent(), vec!["final answer".to_string()]);
}

#[tokio::test]
async fn collapse_setting_collapses_to_one_done_line() {
    let p = P::new().await;
    p.bind("chan", "agent-a").await;
    p.set_display("agent-a", ProgressDisplay::Collapse).await;
    p.fast_progress();
    let msg = long_tool_run(&p, |f| f.push_response(text_response("final answer"))).await;

    single_progress_message(&p, &msg);
    let ops = p.ops();
    assert!(
        !ops.iter().any(|o| matches!(o, ProgressOp::Delete { .. })),
        "{ops:#?}"
    );
    let Some(ProgressOp::Edit { text, .. }) = ops.last() else {
        panic!("final op is an edit: {ops:#?}");
    };
    assert_eq!(text.lines().count(), 1, "one line: {text:?}");
    assert!(text.contains("Done"), "{text}");
    assert_eq!(p.sent(), vec!["final answer".to_string()]);
}

#[tokio::test]
async fn failure_with_delete_setting_keeps_progress_and_marks_failure() {
    let p = P::new().await;
    p.bind("chan", "agent-a").await;
    p.set_display("agent-a", ProgressDisplay::Delete).await;
    p.fast_progress();
    let msg = long_tool_run(&p, |f| {
        f.push_error(ProviderError::Other("boom".into()), vec![])
    })
    .await;

    single_progress_message(&p, &msg);
    let ops = p.ops();
    assert!(
        !ops.iter().any(|o| matches!(o, ProgressOp::Delete { .. })),
        "a failed run keeps its progress message: {ops:#?}"
    );
    let Some(ProgressOp::Edit { text, .. }) = ops.last() else {
        panic!("final op is an edit: {ops:#?}");
    };
    assert!(text.contains('✗'), "marks the failure: {text}");
    assert!(!text.contains("Working…"), "{text}");
    assert_eq!(p.sent().len(), 1, "the error text is sent");
    assert_eq!(
        p.statuses_of(&msg.source),
        vec![RunStatus::Working, RunStatus::Failed]
    );
}

#[tokio::test]
async fn failure_with_collapse_setting_does_not_collapse() {
    let p = P::new().await;
    p.bind("chan", "agent-a").await;
    p.set_display("agent-a", ProgressDisplay::Collapse).await;
    p.fast_progress();
    let msg = long_tool_run(&p, |f| {
        f.push_error(ProviderError::Other("boom".into()), vec![])
    })
    .await;
    single_progress_message(&p, &msg);
    let ops = p.ops();
    let Some(ProgressOp::Edit { text, .. }) = ops.last() else {
        panic!("final op is an edit: {ops:#?}");
    };
    assert!(text.contains('✗'), "{text}");
    assert!(!text.contains("Done"), "{text}");
}

#[tokio::test]
async fn short_run_posts_no_progress() {
    let p = P::new().await;
    p.open_gate();
    p.bind("chan", "agent-a").await;
    p.assembly.chat.set_progress_config(ProgressConfig {
        delay: Duration::from_secs(2),
        min_edit: Duration::from_millis(20),
        idle_refresh: Duration::from_secs(10),
        finish_timeout: Duration::from_secs(2),
    });
    p.sandbox.push_output(0, "hi\n");
    p.fake.push_response(bash_call("c1"));
    p.fake.push_response(text_response("quick"));
    let msg = message("chan", "t", "quick one");
    p.handle(msg.clone()).await;
    // Nothing may appear later either.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(p.ops().is_empty(), "{:#?}", p.ops());
    assert_eq!(p.sent(), vec!["quick".to_string()]);
    assert_eq!(
        p.statuses_of(&msg.source),
        vec![RunStatus::Working, RunStatus::Done]
    );
}

#[tokio::test]
async fn short_run_with_default_config_posts_no_progress() {
    let p = P::new().await;
    p.open_gate();
    p.bind("chan", "agent-a").await;
    p.fake.push_response(text_response("quick"));
    p.handle(message("chan", "t", "hi")).await;
    assert!(p.ops().is_empty(), "{:#?}", p.ops());
}

#[tokio::test]
async fn unsupported_progress_still_replies_and_sets_status() {
    let p = P::new().await;
    p.bind("chan", "agent-a").await;
    p.fast_progress();
    p.channel.progress_unsupported.store(true, Ordering::SeqCst);
    p.sandbox.push_output(0, "hi\n");
    p.fake.push_response(bash_call("c1"));
    p.fake.push_response(text_response("final"));
    let msg = message("chan", "t", "long");
    p.release(1);
    let h = p.spawn(msg.clone());
    wait_until("second model call", || p.entered() >= 2).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    p.release(1);
    tokio::time::timeout(Duration::from_secs(10), h)
        .await
        .unwrap()
        .unwrap();
    assert!(
        p.ops().is_empty(),
        "no edits/deletes without a posted message: {:#?}",
        p.ops()
    );
    assert_eq!(p.sent(), vec!["final".to_string()]);
    assert_eq!(
        p.statuses_of(&msg.source),
        vec![RunStatus::Working, RunStatus::Done]
    );
}

#[tokio::test]
async fn failing_progress_ops_still_reply() {
    let p = P::new().await;
    p.bind("chan", "agent-a").await;
    p.fast_progress();
    p.channel.fail_progress(Some("Missing Access"));
    p.sandbox.push_output(0, "hi\n");
    p.fake.push_response(bash_call("c1"));
    p.fake.push_response(text_response("final"));
    let msg = message("chan", "t", "long");
    p.release(1);
    let h = p.spawn(msg.clone());
    wait_until("second model call", || p.entered() >= 2).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    p.release(1);
    tokio::time::timeout(Duration::from_secs(10), h)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(p.sent(), vec!["final".to_string()]);
    assert_eq!(
        p.statuses_of(&msg.source),
        vec![RunStatus::Working, RunStatus::Done]
    );
}

// ---------------------------------------------------------------------------
// 10. Scheduled runs
// ---------------------------------------------------------------------------

#[tokio::test]
async fn scheduled_runs_produce_no_status_or_progress() {
    let p = P::new().await;
    p.fast_progress();
    let key = p
        .store
        .tenant(TEST_TENANT_ID)
        .agent_by_slug(&id("agent-a"))
        .await
        .unwrap()
        .key();
    p.store
        .tenant(TEST_TENANT_ID)
        .bind_channel(FakeChannel::KIND, "chan", key, "admin")
        .await
        .unwrap();
    let schedule = p
        .assembly
        .scheduler
        .service(TEST_TENANT_ID)
        .add(
            &id("agent-a"),
            NewScheduleRequest {
                channel_kind: FakeChannel::KIND.into(),
                channel_key: "chan".into(),
                cron: "0 9 * * *".into(),
                timezone: "UTC".into(),
                prompt: "daily".into(),
                created_by: "admin".into(),
            },
        )
        .await
        .unwrap()
        .id;
    p.sandbox.push_output(0, "hi\n");
    p.fake.push_response(bash_call("c1"));
    p.fake.push_response(text_response("the summary"));
    p.release(1);
    let run = async {
        p.assembly
            .scheduler
            .service(TEST_TENANT_ID)
            .run_now(&id("agent-a"), schedule)
            .await
            .unwrap();
        p.assembly.scheduler.wait_idle().await;
    };
    let control = async {
        wait_until("second model call", || p.entered() >= 2).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        p.release(1);
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(run, control)
    })
    .await
    .unwrap();
    assert!(
        p.sent().last().unwrap().ends_with("the summary"),
        "{:?}",
        p.sent()
    );
    assert!(p.statuses().is_empty(), "{:?}", p.statuses());
    assert!(p.ops().is_empty(), "{:#?}", p.ops());
}
