//! Exercises every adapter trait through trait objects using the fakes,
//! proving the traits are object-safe and the fakes behave as documented.

use std::sync::Arc;

use agents_core::AgentId;
use agents_core::channel::{ChannelAdapter, ConversationRef, OutboundMessage, OutboundTarget};
use agents_core::connector::{ConnectorAdapter, ToolError};
use agents_core::testing::{FakeChannel, FakeConnector};

#[tokio::test]
async fn channel_records_and_creates_conversations() {
    let ch: Arc<dyn ChannelAdapter> = Arc::new(FakeChannel::default());
    let conv = ch
        .send(
            OutboundTarget::NewConversation {
                channel_kind: "fake".into(),
                channel_key: "c1".into(),
                title: "t".into(),
            },
            OutboundMessage { text: "hi".into() },
        )
        .await
        .unwrap();
    assert_eq!(conv.channel_key, "c1");
    let again = ch
        .send(
            OutboundTarget::Conversation(conv.clone()),
            OutboundMessage { text: "2".into() },
        )
        .await
        .unwrap();
    assert_eq!(again, conv);
    ch.indicate_working(&ConversationRef { ..conv })
        .await
        .unwrap();
}

#[tokio::test]
async fn connector_is_scoped_by_agent() {
    let fake = Arc::new(FakeConnector::default());
    let c: Arc<dyn ConnectorAdapter> = fake.clone();
    let a = AgentId::new("agent-a").unwrap();
    let r = c
        .call_tool(&a, "echo", serde_json::json!({"text": "x"}))
        .await
        .unwrap();
    assert_eq!(r.text, "x");
    assert!(matches!(
        c.call_tool(&a, "nope", serde_json::json!({})).await,
        Err(ToolError::UnknownTool(_))
    ));
    assert_eq!(fake.calls.lock().unwrap()[0].0, a);
}
