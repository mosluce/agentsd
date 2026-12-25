//! The console chat runtime (console-webchat D1): what the console's Chat
//! page needs from the platform — the live hub shared with the console
//! channel adapter, handing members' messages to the chat path, resetting
//! direct-message conversations and ending live streams at shutdown.

use std::sync::Arc;

use agents_channel_console::{ChatHub, ConsoleChannels};
use agents_core::TenantId;
use agents_core::channel::{ConversationRef, InboundMessage};
use agents_store::Store;
use async_trait::async_trait;
use tokio::sync::watch;

use crate::chat::ChatHandler;

/// [`agents_web::console::ConsoleChat`] of `agentsd run`.
pub struct ConsoleRuntimeChat {
    chat: Arc<ChatHandler>,
    hub: Arc<ChatHub>,
    streams: watch::Receiver<bool>,
    max_message_chars: usize,
}

impl ConsoleRuntimeChat {
    pub fn new(
        chat: Arc<ChatHandler>,
        channels: &ConsoleChannels,
        streams: watch::Receiver<bool>,
        max_message_chars: usize,
    ) -> Self {
        Self {
            chat,
            hub: channels.hub().clone(),
            streams,
            max_message_chars,
        }
    }
}

#[async_trait]
impl agents_web::console::ConsoleChat for ConsoleRuntimeChat {
    fn hub(&self) -> Arc<ChatHub> {
        self.hub.clone()
    }

    fn accepting(&self) -> bool {
        self.chat.is_accepting()
    }

    fn dispatch(&self, tenant: TenantId, msg: InboundMessage) {
        agents_core::order::spawn_handle(Arc::new(self.chat.for_tenant(tenant)), msg);
    }

    async fn reset_direct(
        &self,
        tenant: TenantId,
        conversation: ConversationRef,
    ) -> Result<(), String> {
        self.chat
            .reset_console_direct_for(tenant, conversation)
            .await
            .map_err(|e| e.to_string())
    }

    fn shutdown(&self) -> watch::Receiver<bool> {
        self.streams.clone()
    }

    fn max_message_chars(&self) -> usize {
        self.max_message_chars
    }
}

/// Marks console messages still `working` from a previous process as
/// failed: no run survives a restart, so none of them gets an answer any
/// more (console-webchat D4). Called at start-up, before any message is
/// accepted.
pub async fn fail_interrupted_console_messages(store: &Store) {
    match store
        .operator()
        .fail_stale_console_entries(chrono::Utc::now())
        .await
    {
        Ok(0) => {}
        Ok(n) => tracing::info!(
            messages = n,
            "marked console messages left by the previous process as failed"
        ),
        Err(e) => tracing::warn!(error = %e, "cannot mark interrupted console messages"),
    }
}
