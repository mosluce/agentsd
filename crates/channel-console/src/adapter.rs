//! The console channel adapter (console-webchat D5).

use std::sync::Arc;

use agents_core::TenantId;
use agents_core::channel::{
    ChannelAdapter, ChannelError, ConversationRef, InboundHandler, MessageRef, OutboundContext,
    OutboundMessage, OutboundPurpose, OutboundTarget, RunStatus,
};
use agents_store::{
    ConsoleEntryKind, ConsoleEntryStatus, ConsoleThreadKind, NewConsoleEntry, Store,
};
use async_trait::async_trait;

use crate::hub::{ChatEvent, ChatHub};
use crate::{KIND, SCHED_PREFIX};

/// Id of the (only) progress message of a console conversation.
const PROGRESS_ID: &str = "progress";

fn err(msg: impl Into<String>) -> ChannelError {
    ChannelError::Other(msg.into())
}

/// The thread a console conversation lives in: its key for direct
/// messages and session mentions, the session (`channel_key`) for a
/// scheduled run delivered to it (`sched:…`).
pub fn thread_of(conversation: &ConversationRef) -> &str {
    if ConsoleThreadKind::of_id(&conversation.conversation_key).is_some() {
        &conversation.conversation_key
    } else {
        &conversation.channel_key
    }
}

/// Every tenant's console channel. Cheap to clone.
#[derive(Clone)]
pub struct ConsoleChannels {
    store: Store,
    hub: Arc<ChatHub>,
}

impl ConsoleChannels {
    pub fn new(store: Store, hub: Arc<ChatHub>) -> Self {
        Self { store, hub }
    }

    pub fn hub(&self) -> &Arc<ChatHub> {
        &self.hub
    }

    /// `tenant`'s console channel.
    pub fn for_tenant(&self, tenant: TenantId) -> Arc<dyn ChannelAdapter> {
        Arc::new(ConsoleChannel {
            store: self.store.clone(),
            hub: self.hub.clone(),
            tenant,
        })
    }
}

/// One tenant's console channel.
pub struct ConsoleChannel {
    store: Store,
    hub: Arc<ChatHub>,
    tenant: TenantId,
}

impl ConsoleChannel {
    async fn append(&self, thread: &str, entry: NewConsoleEntry) -> Result<(), ChannelError> {
        let written = self
            .store
            .tenant(self.tenant)
            .append_console_entry(thread, &entry)
            .await
            .map_err(|e| err(format!("console: cannot write to thread {thread}: {e}")))?;
        self.hub
            .publish(self.tenant, thread, ChatEvent::Entry(written));
        Ok(())
    }
}

fn entry_kind(purpose: OutboundPurpose) -> ConsoleEntryKind {
    match purpose {
        OutboundPurpose::Reply => ConsoleEntryKind::Reply,
        OutboundPurpose::Schedule => ConsoleEntryKind::Schedule,
        OutboundPurpose::Proposal => ConsoleEntryKind::Proposal,
        OutboundPurpose::Notice => ConsoleEntryKind::Notice,
    }
}

#[async_trait]
impl ChannelAdapter for ConsoleChannel {
    fn kind(&self) -> &'static str {
        KIND
    }

    /// Inbound console messages are handed over by the web side.
    async fn run(&self, _handler: Arc<dyn InboundHandler>) -> Result<(), ChannelError> {
        Ok(())
    }

    async fn send(
        &self,
        target: OutboundTarget,
        msg: OutboundMessage,
    ) -> Result<ConversationRef, ChannelError> {
        self.send_with(target, msg, OutboundContext::default())
            .await
    }

    async fn send_with(
        &self,
        target: OutboundTarget,
        msg: OutboundMessage,
        context: OutboundContext,
    ) -> Result<ConversationRef, ChannelError> {
        match target {
            OutboundTarget::Conversation(c) => {
                if c.channel_kind != KIND {
                    return Err(err("not a console conversation"));
                }
                let kind = if c.conversation_key.starts_with(SCHED_PREFIX)
                    && context.purpose == OutboundPurpose::Reply
                {
                    ConsoleEntryKind::Schedule
                } else {
                    entry_kind(context.purpose)
                };
                self.append(thread_of(&c), NewConsoleEntry::system(kind, msg.text))
                    .await?;
                Ok(c)
            }
            OutboundTarget::NewConversation {
                channel_kind,
                channel_key,
                title,
            } => {
                if channel_kind != KIND {
                    return Err(err("not a console channel"));
                }
                if ConsoleThreadKind::of_id(&channel_key) != Some(ConsoleThreadKind::Session) {
                    return Err(err(
                        "new conversations are only supported in console sessions",
                    ));
                }
                let text = match title.trim() {
                    "" => msg.text,
                    t => format!("{t}\n\n{}", msg.text),
                };
                self.append(
                    &channel_key,
                    NewConsoleEntry::system(entry_kind(context.purpose), text),
                )
                .await?;
                Ok(ConversationRef {
                    channel_kind: KIND.to_owned(),
                    conversation_key: format!("{SCHED_PREFIX}{}", uuid::Uuid::new_v4().simple()),
                    channel_key,
                })
            }
            OutboundTarget::DirectMessage { .. } => {
                Err(err("direct messages are not supported on the console"))
            }
        }
    }

    async fn indicate_working(&self, _conversation: &ConversationRef) -> Result<(), ChannelError> {
        Ok(())
    }

    async fn set_status(&self, msg: &MessageRef, status: RunStatus) -> Result<(), ChannelError> {
        if msg.channel_kind != KIND {
            return Ok(());
        }
        let Ok(seq) = msg.message_id.parse::<i64>() else {
            return Err(err("console: invalid message id"));
        };
        let status = match status {
            RunStatus::Working => ConsoleEntryStatus::Working,
            RunStatus::Done => ConsoleEntryStatus::Done,
            RunStatus::Failed => ConsoleEntryStatus::Failed,
        };
        let thread = msg.channel_key.as_str();
        let found = self
            .store
            .tenant(self.tenant)
            .set_console_entry_status(thread, seq, status)
            .await
            .map_err(|e| err(format!("console: cannot set the status: {e}")))?;
        if found {
            self.hub
                .publish(self.tenant, thread, ChatEvent::Status { seq, status });
        }
        Ok(())
    }

    async fn post_progress(
        &self,
        conversation: &ConversationRef,
        text: &str,
    ) -> Result<Option<String>, ChannelError> {
        self.hub.publish(
            self.tenant,
            thread_of(conversation),
            ChatEvent::Progress(Some(text.to_owned())),
        );
        Ok(Some(PROGRESS_ID.to_owned()))
    }

    async fn edit_progress(
        &self,
        conversation: &ConversationRef,
        _id: &str,
        text: &str,
    ) -> Result<(), ChannelError> {
        self.hub.publish(
            self.tenant,
            thread_of(conversation),
            ChatEvent::Progress(Some(text.to_owned())),
        );
        Ok(())
    }

    async fn delete_progress(
        &self,
        conversation: &ConversationRef,
        _id: &str,
    ) -> Result<(), ChannelError> {
        self.hub.publish(
            self.tenant,
            thread_of(conversation),
            ChatEvent::Progress(None),
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agents_store::{AgentDefinition, ConsoleEntry, TenantStore};

    async fn setup() -> (
        ConsoleChannels,
        TenantStore,
        TenantId,
        agents_core::AgentKey,
    ) {
        let store = Store::open_in_memory().await.unwrap();
        let tenant = store.operator().create_tenant("t", "owner").await.unwrap();
        let ts = store.tenant(tenant.id);
        let def = AgentDefinition {
            slug: agents_core::AgentId::new("helper").unwrap(),
            name: "Helper".into(),
            model: "m".into(),
            effort: Default::default(),
            network: Default::default(),
            instructions: String::new(),
            connectors: vec![],
            resources: None,
            disabled: false,
        };
        let agent = ts.create_agent(def).await.unwrap().key;
        (
            ConsoleChannels::new(store, Arc::new(ChatHub::new())),
            ts,
            tenant.id,
            agent,
        )
    }

    fn conv(thread: &str) -> ConversationRef {
        ConversationRef {
            channel_kind: KIND.into(),
            channel_key: thread.into(),
            conversation_key: thread.into(),
        }
    }

    fn reply(text: &str) -> OutboundMessage {
        OutboundMessage { text: text.into() }
    }

    fn ctx(purpose: OutboundPurpose) -> OutboundContext {
        OutboundContext {
            purpose,
            agent: None,
        }
    }

    async fn entries(ts: &TenantStore, thread: &str) -> Vec<ConsoleEntry> {
        ts.console_entries_tail(thread, 100).await.unwrap()
    }

    #[tokio::test]
    async fn replies_go_to_their_thread_and_are_published() {
        let (channels, ts, t, agent) = setup().await;
        let d = ts.console_dm("owner", agent).await.unwrap();
        let other = ts.console_dm("ken", agent).await.unwrap();
        let mut rx = channels.hub().subscribe(t, &d.id);
        let ch = channels.for_tenant(t);
        ch.send_with(
            OutboundTarget::Conversation(conv(&d.id)),
            reply("hello"),
            ctx(OutboundPurpose::Reply),
        )
        .await
        .unwrap();
        ch.send_with(
            OutboundTarget::Conversation(conv(&d.id)),
            reply("quota"),
            ctx(OutboundPurpose::Notice),
        )
        .await
        .unwrap();
        let es = entries(&ts, &d.id).await;
        assert_eq!(
            es.iter()
                .map(|e| (e.kind, e.text.as_str()))
                .collect::<Vec<_>>(),
            [
                (ConsoleEntryKind::Reply, "hello"),
                (ConsoleEntryKind::Notice, "quota")
            ]
        );
        assert!(entries(&ts, &other.id).await.is_empty());
        match rx.recv().await.unwrap() {
            ChatEvent::Entry(e) => assert_eq!(e.text, "hello"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn scheduled_results_go_into_the_session_as_their_own_conversation() {
        let (channels, ts, t, agent) = setup().await;
        let s = ts
            .create_console_session(agent, "S", "owner")
            .await
            .unwrap();
        let ch = channels.for_tenant(t);
        let c = ch
            .send_with(
                OutboundTarget::NewConversation {
                    channel_kind: KIND.into(),
                    channel_key: s.id.clone(),
                    title: "Daily news".into(),
                },
                reply("today"),
                ctx(OutboundPurpose::Schedule),
            )
            .await
            .unwrap();
        assert!(c.conversation_key.starts_with(SCHED_PREFIX));
        assert_eq!(c.channel_key, s.id);
        assert_eq!(thread_of(&c), s.id);
        // A later reply in that conversation (e.g. a failure) also lands
        // in the session.
        ch.send_with(
            OutboundTarget::Conversation(c),
            reply("more"),
            ctx(OutboundPurpose::Reply),
        )
        .await
        .unwrap();
        let es = entries(&ts, &s.id).await;
        assert_eq!(es[0].kind, ConsoleEntryKind::Schedule);
        assert_eq!(es[0].text, "Daily news\n\ntoday");
        assert_eq!(es[1].kind, ConsoleEntryKind::Schedule);
    }

    #[tokio::test]
    async fn deleted_sessions_and_direct_messages_fail() {
        let (channels, ts, t, agent) = setup().await;
        let s = ts
            .create_console_session(agent, "S", "owner")
            .await
            .unwrap();
        ts.delete_console_session(&s.id).await.unwrap();
        let ch = channels.for_tenant(t);
        let new_in = |key: &str| OutboundTarget::NewConversation {
            channel_kind: KIND.into(),
            channel_key: key.into(),
            title: String::new(),
        };
        assert!(
            ch.send_with(new_in(&s.id), reply("x"), ctx(OutboundPurpose::Schedule))
                .await
                .is_err()
        );
        let d = ts.console_dm("owner", agent).await.unwrap();
        assert!(
            ch.send_with(new_in(&d.id), reply("x"), ctx(OutboundPurpose::Schedule))
                .await
                .is_err()
        );
        assert!(
            ch.send_with(
                OutboundTarget::DirectMessage {
                    channel_kind: KIND.into(),
                    user_id: "owner".into()
                },
                reply("x"),
                ctx(OutboundPurpose::Schedule)
            )
            .await
            .is_err()
        );
        // Another tenant's channel cannot write to this tenant's thread.
        let other = channels.for_tenant(TenantId::random());
        assert!(
            other
                .send_with(
                    OutboundTarget::Conversation(conv(&d.id)),
                    reply("x"),
                    ctx(OutboundPurpose::Reply)
                )
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn status_and_progress() {
        let (channels, ts, t, agent) = setup().await;
        let d = ts.console_dm("owner", agent).await.unwrap();
        let e = ts
            .append_console_entry(
                &d.id,
                &NewConsoleEntry {
                    kind: ConsoleEntryKind::Human,
                    author_person: Some("owner".into()),
                    author_name: Some("Mei".into()),
                    text: "hi".into(),
                    triggered: true,
                    status: Some(ConsoleEntryStatus::Working),
                },
            )
            .await
            .unwrap();
        let mut rx = channels.hub().subscribe(t, &d.id);
        let ch = channels.for_tenant(t);
        let source = MessageRef {
            channel_kind: KIND.into(),
            channel_key: d.id.clone(),
            message_id: e.seq.to_string(),
        };
        let id = ch
            .post_progress(&conv(&d.id), "Running a command")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            channels.hub().progress(t, &d.id).as_deref(),
            Some("Running a command")
        );
        ch.delete_progress(&conv(&d.id), &id).await.unwrap();
        ch.set_status(&source, RunStatus::Done).await.unwrap();
        assert_eq!(
            ts.console_entry(&d.id, e.seq)
                .await
                .unwrap()
                .unwrap()
                .status,
            Some(ConsoleEntryStatus::Done)
        );
        assert_eq!(
            rx.recv().await.unwrap(),
            ChatEvent::Progress(Some("Running a command".into()))
        );
        assert_eq!(rx.recv().await.unwrap(), ChatEvent::Progress(None));
        assert_eq!(
            rx.recv().await.unwrap(),
            ChatEvent::Status {
                seq: e.seq,
                status: ConsoleEntryStatus::Done
            }
        );
    }
}
