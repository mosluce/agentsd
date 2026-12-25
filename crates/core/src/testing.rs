//! In-memory fakes of every adapter trait, for tests in any crate.
//! Enabled with the `testing` feature (always on for this crate's own tests).

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::Value;

use crate::channel::{
    ChannelAdapter, ChannelError, ConversationRef, InboundHandler, MessageRef, OutboundMessage,
    OutboundTarget, RunStatus,
};
use crate::connector::{ConnectorAdapter, ToolDef, ToolError, ToolResult};
use crate::{AgentId, AgentKey, AgentSpec, ResourceLimits, TenantId};

/// The well-known tenant of test agents built by [`agent_spec`].
pub const TEST_TENANT_ID: TenantId = TenantId::from_u128(0x0000_0000_0000_4000_8000_0000_0000_0001);

/// Build an [`AgentSpec`] with sensible defaults for tests. The agent
/// belongs to [`TEST_TENANT_ID`] with a key derived from `id`.
pub fn agent_spec(id: &str) -> AgentSpec {
    let slug = AgentId::new(id).expect("valid test agent id");
    AgentSpec {
        tenant_id: TEST_TENANT_ID,
        key: AgentKey::derive(TEST_TENANT_ID, &slug),
        id: slug,
        name: id.to_owned(),
        instructions: String::new(),
        connectors: vec![],
        resources: ResourceLimits::default(),
        workspace_dir: std::env::temp_dir().join("agents-test").join(id),
        disabled: false,
        model: crate::agent::DEFAULT_MODEL.to_owned(),
        effort: crate::agent::Effort::default(),
        network: crate::sandbox::NetworkMode::default(),
    }
}

/// Channel that records outbound messages; inbound messages are injected by
/// calling the handler directly.
#[derive(Default)]
pub struct FakeChannel {
    pub sent: Mutex<Vec<(OutboundTarget, OutboundMessage)>>,
    pub working: Mutex<Vec<ConversationRef>>,
    /// When set, every [`OutboundTarget::DirectMessage`] fails with this
    /// error (e.g. the recipient closed their direct messages).
    pub dm_error: Mutex<Option<String>>,
    next_conversation: Mutex<u64>,
    /// Every [`ChannelAdapter::set_status`] call, in order (also the failed
    /// ones).
    pub statuses: Mutex<Vec<(MessageRef, RunStatus)>>,
    /// Every progress operation, in order (also the failed ones).
    pub progress: Mutex<Vec<ProgressOp>>,
    /// When set, `set_status` fails with this error (e.g. no permission).
    pub status_error: Mutex<Option<String>>,
    /// When set, every progress operation fails with this error.
    pub progress_error: Mutex<Option<String>>,
    /// When true, `post_progress` returns `None` (adapter without editable
    /// messages).
    pub progress_unsupported: std::sync::atomic::AtomicBool,
    next_progress: Mutex<u64>,
}

/// One progress operation recorded by [`FakeChannel`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProgressOp {
    Post {
        conversation: ConversationRef,
        id: String,
        text: String,
    },
    Edit {
        conversation: ConversationRef,
        id: String,
        text: String,
    },
    Delete {
        conversation: ConversationRef,
        id: String,
    },
}

impl FakeChannel {
    pub const KIND: &'static str = "fake";

    /// Makes direct messages fail with `error` (`None`: succeed again).
    pub fn fail_direct_messages(&self, error: Option<&str>) {
        *self.dm_error.lock().unwrap() = error.map(str::to_owned);
    }

    /// Makes `set_status` fail with `error` (`None`: succeed again).
    pub fn fail_status(&self, error: Option<&str>) {
        *self.status_error.lock().unwrap() = error.map(str::to_owned);
    }

    /// Makes progress operations fail with `error` (`None`: succeed again).
    pub fn fail_progress(&self, error: Option<&str>) {
        *self.progress_error.lock().unwrap() = error.map(str::to_owned);
    }

    fn progress_result(&self) -> Result<(), ChannelError> {
        match self.progress_error.lock().unwrap().clone() {
            Some(e) => Err(ChannelError::Other(e)),
            None => Ok(()),
        }
    }
}

#[async_trait]
impl ChannelAdapter for FakeChannel {
    fn kind(&self) -> &'static str {
        Self::KIND
    }

    async fn run(&self, _handler: Arc<dyn InboundHandler>) -> Result<(), ChannelError> {
        Ok(())
    }

    async fn send(
        &self,
        target: OutboundTarget,
        msg: OutboundMessage,
    ) -> Result<ConversationRef, ChannelError> {
        let conv = match &target {
            OutboundTarget::Conversation(c) => c.clone(),
            OutboundTarget::NewConversation {
                channel_kind,
                channel_key,
                ..
            } => {
                let mut n = self.next_conversation.lock().unwrap();
                *n += 1;
                ConversationRef {
                    channel_kind: channel_kind.clone(),
                    channel_key: channel_key.clone(),
                    conversation_key: format!("conv-{n}"),
                }
            }
            OutboundTarget::DirectMessage {
                channel_kind,
                user_id,
            } => {
                if let Some(e) = self.dm_error.lock().unwrap().clone() {
                    return Err(ChannelError::Other(e));
                }
                ConversationRef {
                    channel_kind: channel_kind.clone(),
                    channel_key: user_id.clone(),
                    conversation_key: format!("dm-{user_id}"),
                }
            }
        };
        self.sent.lock().unwrap().push((target, msg));
        Ok(conv)
    }

    async fn indicate_working(&self, conversation: &ConversationRef) -> Result<(), ChannelError> {
        self.working.lock().unwrap().push(conversation.clone());
        Ok(())
    }

    async fn set_status(&self, msg: &MessageRef, status: RunStatus) -> Result<(), ChannelError> {
        self.statuses.lock().unwrap().push((msg.clone(), status));
        match self.status_error.lock().unwrap().clone() {
            Some(e) => Err(ChannelError::Other(e)),
            None => Ok(()),
        }
    }

    async fn post_progress(
        &self,
        conversation: &ConversationRef,
        text: &str,
    ) -> Result<Option<String>, ChannelError> {
        if self
            .progress_unsupported
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Ok(None);
        }
        let id = {
            let mut n = self.next_progress.lock().unwrap();
            *n += 1;
            format!("progress-{n}")
        };
        self.progress.lock().unwrap().push(ProgressOp::Post {
            conversation: conversation.clone(),
            id: id.clone(),
            text: text.to_owned(),
        });
        self.progress_result().map(|()| Some(id))
    }

    async fn edit_progress(
        &self,
        conversation: &ConversationRef,
        id: &str,
        text: &str,
    ) -> Result<(), ChannelError> {
        self.progress.lock().unwrap().push(ProgressOp::Edit {
            conversation: conversation.clone(),
            id: id.to_owned(),
            text: text.to_owned(),
        });
        self.progress_result()
    }

    async fn delete_progress(
        &self,
        conversation: &ConversationRef,
        id: &str,
    ) -> Result<(), ChannelError> {
        self.progress.lock().unwrap().push(ProgressOp::Delete {
            conversation: conversation.clone(),
            id: id.to_owned(),
        });
        self.progress_result()
    }
}

/// Connector with a single `echo` tool that records calls per agent.
#[derive(Default)]
pub struct FakeConnector {
    pub calls: Mutex<Vec<(AgentId, String, Value)>>,
}

#[async_trait]
impl ConnectorAdapter for FakeConnector {
    fn id(&self) -> &'static str {
        "fake"
    }

    fn tools(&self) -> Vec<ToolDef> {
        vec![ToolDef {
            name: "echo".into(),
            description: "Echo the `text` argument".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": { "text": { "type": "string" } },
                "required": ["text"]
            }),
        }]
    }

    async fn call_tool(
        &self,
        agent: &AgentId,
        tool: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        self.calls
            .lock()
            .unwrap()
            .push((agent.clone(), tool.into(), args.clone()));
        if tool != "echo" {
            return Err(ToolError::UnknownTool(tool.into()));
        }
        let text = args
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::InvalidArguments("missing `text`".into()))?;
        Ok(ToolResult { text: text.into() })
    }
}

/// Call before installing a thread-scoped tracing subscriber
/// (`tracing::subscriber::set_default` / `with_default`) to capture logs in
/// a test.
///
/// While exactly one dispatcher is registered, tracing-core caches each
/// callsite's interest from the default dispatcher of whichever thread
/// registers the callsite first. Tests of the same binary run in parallel
/// on threads without a subscriber, so a callsite they reach first is cached
/// as `Interest::never` and the capturing test silently misses its events
/// (flaky, mostly on many-core machines). Keeping a second, no-op dispatcher
/// registered for the rest of the process makes interest the combination of
/// all registered dispatchers ("sometimes"), so every event is checked
/// against the current thread's own subscriber. Registering it also rebuilds
/// the interest of callsites cached before.
pub fn ensure_log_capture() {
    static SECOND: std::sync::LazyLock<tracing::Dispatch> = std::sync::LazyLock::new(|| {
        tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default())
    });
    std::sync::LazyLock::force(&SECOND);
}
