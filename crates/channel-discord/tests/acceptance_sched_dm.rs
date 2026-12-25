//! Acceptance (agent-schedules, task 1.4): a scheduled result addressed to a
//! user is delivered by opening a DM with the tenant's bot and sending
//! there; when Discord refuses (closed DMs, no shared server) the error
//! comes back and nothing is posted anywhere else.

use std::sync::Mutex;

use agents_channel_discord::{ChannelPlacement, DiscordApi, deliver};
use agents_core::channel::{ChannelError, OutboundMessage, OutboundTarget};
use async_trait::async_trait;

#[derive(Default)]
struct Fake {
    /// Users whose DMs are closed: opening works, sending fails.
    closed: Vec<&'static str>,
    /// Users sharing no server with the bot: opening already fails.
    unreachable: Vec<&'static str>,
    log: Mutex<Vec<String>>,
}

impl Fake {
    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
    fn push(&self, s: String) {
        self.log.lock().unwrap().push(s);
    }
}

#[async_trait]
impl DiscordApi for Fake {
    async fn placement(&self, c: &str) -> Result<ChannelPlacement, ChannelError> {
        self.push(format!("placement {c}"));
        Ok(ChannelPlacement::Main)
    }
    async fn create_thread_from_message(
        &self,
        c: &str,
        _: &str,
        _: &str,
    ) -> Result<String, ChannelError> {
        self.push(format!("thread-from-message {c}"));
        Ok("t".into())
    }
    async fn create_thread(&self, c: &str, _: &str) -> Result<String, ChannelError> {
        self.push(format!("thread {c}"));
        Ok("t".into())
    }
    async fn send_message(&self, c: &str, _: &str) -> Result<(), ChannelError> {
        self.push(format!("send {c}"));
        if let Some(user) = c.strip_prefix("dmchan-")
            && self.closed.contains(&user)
        {
            return Err(ChannelError::Other(
                "Cannot send messages to this user (50007)".into(),
            ));
        }
        Ok(())
    }
    async fn reply(&self, c: &str, _: &str, _: &str) -> Result<(), ChannelError> {
        self.push(format!("reply {c}"));
        Ok(())
    }
    async fn broadcast_typing(&self, _: &str) -> Result<(), ChannelError> {
        Ok(())
    }
    async fn open_dm(&self, user: &str) -> Result<String, ChannelError> {
        self.push(format!("open_dm {user}"));
        if self.unreachable.contains(&user) {
            return Err(ChannelError::Other(
                "Cannot send messages to this user (50007)".into(),
            ));
        }
        Ok(format!("dmchan-{user}"))
    }
}

fn to_user(user: &str) -> OutboundTarget {
    OutboundTarget::DirectMessage {
        channel_kind: "discord".into(),
        user_id: user.into(),
    }
}

fn msg(len: usize) -> OutboundMessage {
    OutboundMessage {
        text: "x".repeat(len),
    }
}

#[tokio::test]
async fn opens_the_dm_then_sends_every_chunk_there() {
    let api = Fake::default();
    let conv = deliver(&api, to_user("111"), msg(4500)).await.unwrap();
    assert_eq!(conv.channel_kind, "discord");
    assert_eq!(conv.channel_key, "111");
    assert_eq!(conv.conversation_key, "dmchan-111");
    let log = api.log();
    assert_eq!(log[0], "open_dm 111");
    assert!(log.len() >= 4, "4500 chars need three messages: {log:?}");
    assert!(log[1..].iter().all(|l| l == "send dmchan-111"), "{log:?}");
}

#[tokio::test]
async fn closed_dms_fail_without_posting_anywhere_else() {
    let api = Fake {
        closed: vec!["111"],
        ..Fake::default()
    };
    let err = deliver(&api, to_user("111"), msg(10)).await.unwrap_err();
    assert!(err.to_string().contains("50007"), "{err}");
    assert_eq!(api.log(), vec!["open_dm 111", "send dmchan-111"]);
}

#[tokio::test]
async fn no_shared_server_fails_without_posting_anywhere() {
    let api = Fake {
        unreachable: vec!["111"],
        ..Fake::default()
    };
    let err = deliver(&api, to_user("111"), msg(10)).await.unwrap_err();
    assert!(err.to_string().contains("50007"), "{err}");
    assert_eq!(api.log(), vec!["open_dm 111"]);
}

#[tokio::test]
async fn dm_targets_of_other_adapters_are_refused() {
    let api = Fake::default();
    let target = OutboundTarget::DirectMessage {
        channel_kind: "slack".into(),
        user_id: "111".into(),
    };
    assert!(deliver(&api, target, msg(10)).await.is_err());
    assert!(api.log().is_empty());
}
