//! Blind acceptance tests for discord-progress-feedback: processing-status
//! reactions (spec "處理狀態 reaction", design D3), progress messages and
//! `InboundMessage.source` filled by the router.

mod common;

use std::sync::{Arc, Mutex};

use agents_channel_discord::{
    ChannelPlacement, DISCORD_MESSAGE_LIMIT, DiscordApi, KIND, MessageEvent, MessageRouter,
    TenantDiscordChannel,
};
use agents_core::channel::{ChannelAdapter, ChannelError, ConversationRef, MessageRef, RunStatus};
use async_trait::async_trait;
use common::*;

/// Records reaction and progress-message calls; can fail on demand.
#[derive(Default)]
struct RecApi {
    calls: Mutex<Vec<String>>,
    fail_reactions: bool,
}

impl RecApi {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl DiscordApi for RecApi {
    async fn placement(&self, _: &str) -> Result<ChannelPlacement, ChannelError> {
        unreachable!()
    }
    async fn create_thread_from_message(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<String, ChannelError> {
        unreachable!()
    }
    async fn create_thread(&self, _: &str, _: &str) -> Result<String, ChannelError> {
        unreachable!()
    }
    async fn send_message(&self, _: &str, _: &str) -> Result<(), ChannelError> {
        unreachable!()
    }
    async fn reply(&self, _: &str, _: &str, _: &str) -> Result<(), ChannelError> {
        unreachable!()
    }
    async fn broadcast_typing(&self, _: &str) -> Result<(), ChannelError> {
        Ok(())
    }
    async fn create_reaction(&self, c: &str, m: &str, e: &str) -> Result<(), ChannelError> {
        self.calls.lock().unwrap().push(format!("add {c} {m} {e}"));
        if self.fail_reactions {
            return Err(ChannelError::Other("Missing Permissions".into()));
        }
        Ok(())
    }
    async fn delete_own_reaction(&self, c: &str, m: &str, e: &str) -> Result<(), ChannelError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("remove {c} {m} {e}"));
        if self.fail_reactions {
            return Err(ChannelError::Other("Missing Permissions".into()));
        }
        Ok(())
    }
    async fn send_message_id(&self, c: &str, content: &str) -> Result<String, ChannelError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("post {c} {}", content.chars().count()));
        Ok("pm-9".into())
    }
    async fn edit_message(&self, c: &str, m: &str, content: &str) -> Result<(), ChannelError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("edit {c} {m} {}", content.chars().count()));
        Ok(())
    }
    async fn delete_message(&self, c: &str, m: &str) -> Result<(), ChannelError> {
        self.calls.lock().unwrap().push(format!("delete {c} {m}"));
        Ok(())
    }
}

fn adapter(api: &Arc<RecApi>) -> TenantDiscordChannel {
    TenantDiscordChannel::new(api.clone())
}

fn src(channel: &str, message: &str) -> MessageRef {
    MessageRef {
        channel_kind: KIND.into(),
        channel_key: channel.into(),
        message_id: message.into(),
    }
}

fn thread_conv() -> ConversationRef {
    ConversationRef {
        channel_kind: KIND.into(),
        channel_key: "c1".into(),
        conversation_key: "t1".into(),
    }
}

#[tokio::test]
async fn working_adds_eyes_on_the_source_channel_not_the_thread() {
    let api = Arc::new(RecApi::default());
    // The message started a thread: source is the parent channel c1.
    adapter(&api)
        .set_status(&src("c1", "m1"), RunStatus::Working)
        .await
        .unwrap();
    assert_eq!(api.calls(), vec!["add c1 m1 👀"]);
}

#[tokio::test]
async fn done_removes_own_eyes_then_adds_check() {
    let api = Arc::new(RecApi::default());
    adapter(&api)
        .set_status(&src("c1", "m1"), RunStatus::Done)
        .await
        .unwrap();
    assert_eq!(api.calls(), vec!["remove c1 m1 👀", "add c1 m1 ✅"]);
}

#[tokio::test]
async fn failed_removes_eyes_then_adds_cross() {
    let api = Arc::new(RecApi::default());
    adapter(&api)
        .set_status(&src("t1", "m2"), RunStatus::Failed)
        .await
        .unwrap();
    assert_eq!(api.calls(), vec!["remove t1 m2 👀", "add t1 m2 ❌"]);
}

#[tokio::test]
async fn failing_reaction_api_returns_err_without_panicking() {
    let api = Arc::new(RecApi {
        fail_reactions: true,
        ..RecApi::default()
    });
    let ch = adapter(&api);
    for status in [RunStatus::Working, RunStatus::Done, RunStatus::Failed] {
        assert!(ch.set_status(&src("c1", "m1"), status).await.is_err());
    }
}

#[tokio::test]
async fn progress_is_posted_edited_and_deleted_in_the_thread() {
    let api = Arc::new(RecApi::default());
    let ch = adapter(&api);
    let id = ch.post_progress(&thread_conv(), "step 1").await.unwrap();
    assert_eq!(id.as_deref(), Some("pm-9"));
    ch.edit_progress(&thread_conv(), "pm-9", "step 2")
        .await
        .unwrap();
    ch.delete_progress(&thread_conv(), "pm-9").await.unwrap();
    assert_eq!(
        api.calls(),
        vec!["post t1 6", "edit t1 pm-9 6", "delete t1 pm-9"]
    );
}

#[tokio::test]
async fn over_long_progress_text_is_truncated_on_a_char_boundary() {
    let api = Arc::new(RecApi::default());
    let ch = adapter(&api);
    let long = "進".repeat(DISCORD_MESSAGE_LIMIT + 500);
    ch.post_progress(&thread_conv(), &long).await.unwrap();
    ch.edit_progress(&thread_conv(), "pm-9", &long)
        .await
        .unwrap();
    let limit = DISCORD_MESSAGE_LIMIT;
    assert!(limit <= 2000);
    assert_eq!(
        api.calls(),
        vec![format!("post t1 {limit}"), format!("edit t1 pm-9 {limit}")]
    );
}

fn msg(channel: &str, message_id: &str, mention: bool) -> MessageEvent {
    MessageEvent {
        guild_id: Some(GUILD.into()),
        channel_id: channel.into(),
        message_id: message_id.into(),
        author: author("500"),
        author_is_bot: false,
        mentions_bot: mention,
        text: "hello".into(),
        attachments: vec![],
        placement: None,
    }
}

#[tokio::test]
async fn router_source_is_the_thread_for_messages_inside_a_thread() {
    let api = FakeApi::default();
    api.thread("th9", "c1", true);
    let inbox = Inbox::default();
    let r = MessageRouter::new(policy(), MemBindings::with(&[("c1", "alpha")]), directory());
    r.route(&api, &inbox, msg("th9", "m7", false))
        .await
        .unwrap();
    let got = inbox.all();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].conversation.conversation_key, "th9");
    assert_eq!(got[0].source, src("th9", "m7"));
}

#[tokio::test]
async fn router_source_is_the_main_channel_when_a_mention_starts_a_thread() {
    let api = FakeApi::default();
    let inbox = Inbox::default();
    let r = MessageRouter::new(policy(), MemBindings::with(&[("c1", "alpha")]), directory());
    r.route(&api, &inbox, msg("c1", "m1", true)).await.unwrap();
    let got = inbox.all();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].conversation.conversation_key, "thread-1");
    assert_eq!(got[0].source, src("c1", "m1"));
}
