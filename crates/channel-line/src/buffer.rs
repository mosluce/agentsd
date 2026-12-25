//! Attachments sent without a mention (design D6): LINE cannot put an
//! image and a mention in one message, so images, videos, audio and files
//! are kept here, in memory only (ids, never content), until the same
//! sender's next triggering message in the same chat takes them.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::events::AttachmentKind;

/// How long an attachment waits for its sender's next triggering message.
pub const BUFFER_TTL: Duration = Duration::from_secs(300);
/// Attachments kept per (chat, sender); the oldest are dropped first.
pub const BUFFER_MAX_PER_KEY: usize = 10;

/// One chat and one sender. `chat_id` is the group id or, for 1:1, the LINE
/// user id.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BufferKey {
    pub chat_id: String,
    pub sender: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Buffered {
    pub message_id: String,
    pub kind: AttachmentKind,
    pub file_name: Option<String>,
    pub file_size: Option<u64>,
    pub received: Instant,
}

#[derive(Debug)]
pub struct AttachmentBuffer {
    ttl: Duration,
    max_per_key: usize,
    items: Mutex<HashMap<BufferKey, VecDeque<Buffered>>>,
}

impl AttachmentBuffer {
    pub fn new(ttl: Duration, max_per_key: usize) -> Self {
        Self {
            ttl,
            max_per_key: max_per_key.max(1),
            items: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<BufferKey, VecDeque<Buffered>>> {
        // Every update leaves the map consistent, so a poisoned lock is fine.
        self.items.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn fresh(&self, item: &Buffered, now: Instant) -> bool {
        now.saturating_duration_since(item.received) < self.ttl
    }

    /// Keeps `item` for `key` (dropping the key's oldest beyond the cap).
    pub fn push(&self, key: BufferKey, item: Buffered) {
        let mut items = self.lock();
        let queue = items.entry(key).or_default();
        queue.push_back(item);
        while queue.len() > self.max_per_key {
            queue.pop_front();
        }
    }

    /// Removes and returns `key`'s attachments still within the TTL at
    /// `now`, oldest first.
    pub fn take(&self, key: &BufferKey, now: Instant) -> Vec<Buffered> {
        let Some(queue) = self.lock().remove(key) else {
            return Vec::new();
        };
        queue.into_iter().filter(|i| self.fresh(i, now)).collect()
    }

    /// Forgets everything older than the TTL at `now`.
    pub fn sweep(&self, now: Instant) {
        let mut items = self.lock();
        items.retain(|_, queue| {
            queue.retain(|i| self.fresh(i, now));
            !queue.is_empty()
        });
    }

    /// Attachments currently kept (all keys), for tests and metrics.
    pub fn len(&self) -> usize {
        self.lock().values().map(VecDeque::len).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(chat: &str, sender: &str) -> BufferKey {
        BufferKey {
            chat_id: chat.to_owned(),
            sender: sender.to_owned(),
        }
    }

    fn item(id: &str, received: Instant) -> Buffered {
        Buffered {
            message_id: id.to_owned(),
            kind: AttachmentKind::Image,
            file_name: None,
            file_size: None,
            received,
        }
    }

    fn ids(items: &[Buffered]) -> Vec<&str> {
        items.iter().map(|i| i.message_id.as_str()).collect()
    }

    #[test]
    fn take_returns_oldest_first_and_removes() {
        let b = AttachmentBuffer::new(BUFFER_TTL, BUFFER_MAX_PER_KEY);
        let t = Instant::now();
        b.push(key("G", "U1"), item("1", t));
        b.push(key("G", "U1"), item("2", t));
        assert_eq!(b.len(), 2);
        assert_eq!(ids(&b.take(&key("G", "U1"), t)), ["1", "2"]);
        assert!(b.is_empty());
        assert!(b.take(&key("G", "U1"), t).is_empty());
    }

    #[test]
    fn senders_and_chats_are_separate() {
        let b = AttachmentBuffer::new(BUFFER_TTL, BUFFER_MAX_PER_KEY);
        let t = Instant::now();
        b.push(key("G", "U1"), item("1", t));
        b.push(key("G", "U2"), item("2", t));
        b.push(key("H", "U1"), item("3", t));
        assert_eq!(ids(&b.take(&key("G", "U2"), t)), ["2"]);
        assert_eq!(ids(&b.take(&key("G", "U1"), t)), ["1"]);
        assert_eq!(b.len(), 1);
    }

    #[test]
    fn cap_drops_oldest() {
        let b = AttachmentBuffer::new(BUFFER_TTL, 3);
        let t = Instant::now();
        for i in 0..5 {
            b.push(key("G", "U"), item(&i.to_string(), t));
        }
        assert_eq!(b.len(), 3);
        assert_eq!(ids(&b.take(&key("G", "U"), t)), ["2", "3", "4"]);
    }

    #[test]
    fn expired_items_are_not_taken_and_are_swept() {
        let b = AttachmentBuffer::new(Duration::from_secs(300), 10);
        let t = Instant::now();
        b.push(key("G", "U"), item("old", t));
        b.push(key("G", "U"), item("new", t + Duration::from_secs(200)));
        b.push(key("G", "V"), item("other", t));
        let later = t + Duration::from_secs(301);
        b.sweep(later);
        assert_eq!(b.len(), 1);
        assert_eq!(ids(&b.take(&key("G", "U"), later)), ["new"]);
        // Expired at take time without a sweep.
        b.push(key("G", "W"), item("w", t));
        assert!(b.take(&key("G", "W"), later).is_empty());
        assert!(b.is_empty());
    }
}
