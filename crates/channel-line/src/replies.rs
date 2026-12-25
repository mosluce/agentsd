//! Pending reply tokens (design D5). Each triggering message leaves its
//! reply token here, queued per LINE chat (group id, or the user id for
//! 1:1). A newer message never replaces an older one (line-reply-first):
//! a chat's runs execute one after the other in message order, so the
//! oldest held token belongs to the run that finishes next. A token is
//! handed out once, whatever its age: LINE decides
//! whether it is still valid, and a refused one falls back to push. The
//! reply window only labels late replies in the logs.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingReply {
    pub reply_token: String,
    /// Quote token of the triggering message (groups quote it).
    pub quote_token: Option<String>,
    pub received: Instant,
}

/// How long an unused token is kept: longer than any run and than the
/// replay limit of saved events (30 minutes by default), so a late result
/// still tries its reply.
pub const TOKEN_RETENTION: Duration = Duration::from_secs(2 * 3600);

/// Most tokens held per chat; beyond it the oldest is dropped (its result
/// is pushed). Bounds memory if results never come for some triggers.
pub const MAX_PER_CHAT: usize = 20;

#[derive(Debug)]
pub struct PendingReplies {
    window: Duration,
    pending: Mutex<HashMap<String, VecDeque<PendingReply>>>,
}

impl PendingReplies {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            pending: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, VecDeque<PendingReply>>> {
        // Every update leaves the map consistent, so a poisoned lock is fine.
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn age(reply: &PendingReply, now: Instant) -> Duration {
        now.saturating_duration_since(reply.received)
    }

    /// The reply window.
    pub fn window(&self) -> Duration {
        self.window
    }

    /// Queues `reply` for `chat_id` after the tokens already held.
    pub fn put(&self, chat_id: &str, reply: PendingReply) {
        let mut map = self.lock();
        let queue = map.entry(chat_id.to_owned()).or_default();
        queue.push_back(reply);
        while queue.len() > MAX_PER_CHAT {
            queue.pop_front();
        }
    }

    /// Removes and returns `chat_id`'s oldest held token, however old.
    pub fn take(&self, chat_id: &str) -> Option<PendingReply> {
        let mut map = self.lock();
        let queue = map.get_mut(chat_id)?;
        let reply = queue.pop_front();
        if queue.is_empty() {
            map.remove(chat_id);
        }
        reply
    }

    /// Whether `reply` is older than the reply window at `now` (logging).
    pub fn is_late(&self, reply: &PendingReply, now: Instant) -> bool {
        Self::age(reply, now) >= self.window
    }

    /// Forgets entries older than [`TOKEN_RETENTION`].
    pub fn sweep(&self, now: Instant) {
        self.lock().retain(|_, queue| {
            queue.retain(|r| Self::age(r, now) < TOKEN_RETENTION);
            !queue.is_empty()
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(token: &str, received: Instant) -> PendingReply {
        PendingReply {
            reply_token: token.to_owned(),
            quote_token: Some(format!("q-{token}")),
            received,
        }
    }

    #[test]
    fn token_is_handed_out_once() {
        let r = PendingReplies::new(Duration::from_secs(50));
        assert_eq!(r.window(), Duration::from_secs(50));
        let t = Instant::now();
        r.put("G", reply("a", t));
        let got = r.take("G").unwrap();
        assert_eq!(got.reply_token, "a");
        assert_eq!(got.quote_token.as_deref(), Some("q-a"));
        assert!(r.take("G").is_none());
    }

    #[test]
    fn tokens_queue_in_order_and_chats_are_separate() {
        let r = PendingReplies::new(Duration::from_secs(50));
        let t = Instant::now();
        r.put("G", reply("a", t));
        r.put("G", reply("b", t));
        r.put("H", reply("c", t));
        assert_eq!(r.take("G").unwrap().reply_token, "a");
        assert_eq!(r.take("H").unwrap().reply_token, "c");
        assert_eq!(r.take("G").unwrap().reply_token, "b");
        assert!(r.take("G").is_none());
    }

    #[test]
    fn a_chat_holds_at_most_max_per_chat_tokens() {
        let r = PendingReplies::new(Duration::from_secs(50));
        let t = Instant::now();
        for i in 0..=MAX_PER_CHAT {
            r.put("G", reply(&i.to_string(), t));
        }
        assert_eq!(r.take("G").unwrap().reply_token, "1");
    }

    #[test]
    fn a_token_past_the_window_is_still_handed_out_and_marked_late() {
        let r = PendingReplies::new(Duration::from_secs(50));
        let t = Instant::now();
        r.put("G", reply("a", t));
        let got = r.take("G").unwrap();
        assert!(!r.is_late(&got, t + Duration::from_secs(49)));
        assert!(r.is_late(&got, t + Duration::from_secs(50)));
        assert!(r.is_late(&got, t + Duration::from_secs(600)));
    }

    #[test]
    fn sweep_forgets_after_the_retention() {
        let r = PendingReplies::new(Duration::from_secs(50));
        let t = Instant::now();
        r.put("old", reply("a", t));
        r.put("new", reply("b", t + Duration::from_secs(600)));
        r.put("mixed", reply("c", t));
        r.put("mixed", reply("d", t + Duration::from_secs(600)));
        r.sweep(t + TOKEN_RETENTION);
        assert!(r.take("old").is_none());
        assert_eq!(r.take("new").unwrap().reply_token, "b");
        assert_eq!(r.take("mixed").unwrap().reply_token, "d");
        assert!(r.take("mixed").is_none());
    }
}
