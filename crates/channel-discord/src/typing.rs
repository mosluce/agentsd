//! "Bot is typing" indicator for the duration of a run.

use std::sync::Arc;
use std::time::Duration;

use agents_core::channel::{ChannelAdapter, ConversationRef};
use tokio::task::JoinHandle;

/// Discord shows a typing indicator for ~10 s; refresh it a bit earlier.
pub const TYPING_INTERVAL: Duration = Duration::from_secs(8);

/// Keeps the indicator alive until dropped.
#[derive(Debug)]
pub struct TypingGuard(JoinHandle<()>);

impl Drop for TypingGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Call [`ChannelAdapter::indicate_working`] now and every
/// [`TYPING_INTERVAL`] until the returned guard is dropped. Failures are
/// logged and otherwise ignored (the indicator is best effort).
pub fn start_typing(
    channel: Arc<dyn ChannelAdapter>,
    conversation: ConversationRef,
) -> TypingGuard {
    start_typing_every(channel, conversation, TYPING_INTERVAL)
}

fn start_typing_every(
    channel: Arc<dyn ChannelAdapter>,
    conversation: ConversationRef,
    period: Duration,
) -> TypingGuard {
    TypingGuard(tokio::spawn(async move {
        let mut tick = tokio::time::interval(period);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if let Err(e) = channel.indicate_working(&conversation).await {
                tracing::debug!(error = %e, "typing indicator failed");
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agents_core::testing::FakeChannel;

    #[tokio::test]
    async fn refreshes_until_guard_dropped() {
        let period = Duration::from_millis(100);
        let channel = Arc::new(FakeChannel::default());
        let conv = ConversationRef {
            channel_kind: "fake".into(),
            channel_key: "c".into(),
            conversation_key: "t".into(),
        };
        let guard = start_typing_every(channel.clone(), conv.clone(), period);
        tokio::time::sleep(period * 5 / 2).await;
        // Immediately, then after one and two periods.
        let sent = channel.working.lock().unwrap().len();
        assert!((2..=4).contains(&sent), "{sent}");
        drop(guard);
        tokio::time::sleep(period / 10).await;
        let after_drop = channel.working.lock().unwrap().len();
        tokio::time::sleep(period * 3).await;
        let working = channel.working.lock().unwrap();
        assert_eq!(
            working.len(),
            after_drop,
            "no refresh after the guard is dropped"
        );
        assert!(working.iter().all(|c| *c == conv));
    }
}
