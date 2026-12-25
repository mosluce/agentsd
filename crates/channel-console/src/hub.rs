//! Live updates of console threads (console-webchat D6).

use std::collections::HashMap;
use std::sync::Mutex;

use agents_core::TenantId;
use agents_store::{ConsoleEntry, ConsoleEntryStatus};
use tokio::sync::broadcast;

/// Events buffered per thread for slow subscribers. A subscriber that falls
/// further behind gets `Lagged` and is expected to reconnect and catch up
/// from the store.
pub const HUB_CAPACITY: usize = 64;

/// A change of one thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatEvent {
    /// A new transcript entry.
    Entry(ConsoleEntry),
    /// The processing state of entry `seq` changed.
    Status {
        seq: i64,
        status: ConsoleEntryStatus,
    },
    /// The run's progress text; `None` once it is removed.
    Progress(Option<String>),
}

type Key = (TenantId, String);

/// Fans changes of each thread out to the members watching it.
#[derive(Default)]
pub struct ChatHub {
    senders: Mutex<HashMap<Key, broadcast::Sender<ChatEvent>>>,
    /// The current progress text of threads with a run in progress, kept
    /// whether or not anyone watches (a member opening the thread mid-run
    /// sees it).
    progress: Mutex<HashMap<Key, String>>,
}

impl std::fmt::Debug for ChatHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatHub").finish_non_exhaustive()
    }
}

impl ChatHub {
    pub fn new() -> Self {
        Self::default()
    }

    /// Subscribes to thread `thread` of `tenant`. Subscribe before reading
    /// the transcript from the store, so nothing written in between is
    /// missed (duplicates are told apart by seq).
    pub fn subscribe(&self, tenant: TenantId, thread: &str) -> broadcast::Receiver<ChatEvent> {
        let mut senders = self.senders.lock().expect("hub lock");
        senders.retain(|_, tx| tx.receiver_count() > 0);
        senders
            .entry((tenant, thread.to_owned()))
            .or_insert_with(|| broadcast::channel(HUB_CAPACITY).0)
            .subscribe()
    }

    /// Sends `event` to everyone watching the thread (nobody: dropped).
    pub fn publish(&self, tenant: TenantId, thread: &str, event: ChatEvent) {
        let key = (tenant, thread.to_owned());
        if let ChatEvent::Progress(p) = &event {
            let mut progress = self.progress.lock().expect("hub lock");
            match p {
                Some(text) => {
                    progress.insert(key.clone(), text.clone());
                }
                None => {
                    progress.remove(&key);
                }
            }
        }
        let mut senders = self.senders.lock().expect("hub lock");
        if let Some(tx) = senders.get(&key)
            && tx.send(event).is_err()
        {
            senders.remove(&key);
        }
    }

    /// The thread's current progress text, if a run is in progress.
    pub fn progress(&self, tenant: TenantId, thread: &str) -> Option<String> {
        self.progress
            .lock()
            .expect("hub lock")
            .get(&(tenant, thread.to_owned()))
            .cloned()
    }

    /// Number of threads with a live subscription (tests).
    pub fn watched_threads(&self) -> usize {
        let mut senders = self.senders.lock().expect("hub lock");
        senders.retain(|_, tx| tx.receiver_count() > 0);
        senders.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn every_subscriber_gets_events_of_its_thread_only() {
        let hub = ChatHub::new();
        let t = TenantId::random();
        let mut a = hub.subscribe(t, "s_1");
        let mut b = hub.subscribe(t, "s_1");
        let mut other = hub.subscribe(t, "s_2");
        let mut other_tenant = hub.subscribe(TenantId::random(), "s_1");
        hub.publish(t, "s_1", ChatEvent::Progress(Some("x".into())));
        assert_eq!(
            a.recv().await.unwrap(),
            ChatEvent::Progress(Some("x".into()))
        );
        assert_eq!(
            b.recv().await.unwrap(),
            ChatEvent::Progress(Some("x".into()))
        );
        assert!(other.try_recv().is_err());
        assert!(other_tenant.try_recv().is_err());
    }

    #[test]
    fn unwatched_threads_are_dropped() {
        let hub = ChatHub::new();
        let t = TenantId::random();
        let a = hub.subscribe(t, "s_1");
        assert_eq!(hub.watched_threads(), 1);
        drop(a);
        assert_eq!(hub.watched_threads(), 0);
        // Publishing to an unwatched thread is fine.
        hub.publish(t, "s_1", ChatEvent::Progress(None));
    }

    #[test]
    fn progress_is_kept_without_subscribers() {
        let hub = ChatHub::new();
        let t = TenantId::random();
        hub.publish(
            t,
            "d_1",
            ChatEvent::Progress(Some("Running a command".into())),
        );
        assert_eq!(hub.progress(t, "d_1").as_deref(), Some("Running a command"));
        hub.publish(t, "d_1", ChatEvent::Progress(None));
        assert_eq!(hub.progress(t, "d_1"), None);
    }
}
