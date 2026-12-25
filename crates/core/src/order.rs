//! Keeps the messages of one conversation in the order they were handed
//! over (inbound-ingress-split D4).
//!
//! Adapters spawn one task per inbound message, in event order. Tokio does
//! not run spawned tasks in spawn order, and a handler does async work
//! (lookups, status marks) before its run queues for the conversation's
//! lock, so a later message could reach that lock first. A [`Turn`] is
//! reserved synchronously when the message is handed over (before the
//! spawn): the handler waits for the turn of the previous message of the
//! same conversation, and passes its own turn on once its run has queued
//! for the conversation's lock ([`mark_queued`]) or once it is done.

use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::channel::{InboundHandler, InboundMessage};

/// Reservations per conversation key: the receiver that fires when the
/// most recent reservation of that key passes its turn on.
#[derive(Default)]
struct Tails {
    tails: Mutex<HashMap<String, (u64, oneshot::Receiver<()>)>>,
    next_id: AtomicU64,
}

/// Hands out [`Turn`]s per conversation key, in reservation order.
#[derive(Default, Clone)]
pub struct ConversationOrder {
    inner: Arc<Tails>,
}

impl ConversationOrder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reserves the next turn of conversation `key`. Synchronous, so the
    /// reservation order is the caller's order.
    pub fn reserve(&self, key: String) -> Turn {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let (done, rx) = oneshot::channel();
        let previous = {
            let mut tails = self.inner.tails.lock().unwrap_or_else(|e| e.into_inner());
            tails
                .insert(key.clone(), (id, rx))
                .map(|(_, previous)| previous)
        };
        Turn(Some(Reserved {
            previous,
            done: Some(done),
            key,
            id,
            order: self.inner.clone(),
        }))
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.inner.tails.lock().unwrap().len()
    }
}

struct Reserved {
    previous: Option<oneshot::Receiver<()>>,
    done: Option<oneshot::Sender<()>>,
    key: String,
    id: u64,
    order: Arc<Tails>,
}

/// A message's place in its conversation's order. Dropping it passes the
/// turn on to the next message of the conversation.
pub struct Turn(Option<Reserved>);

impl Turn {
    /// A turn outside any order: [`Turn::wait`] returns at once.
    pub fn none() -> Self {
        Turn(None)
    }

    /// Waits until the previous message of the conversation has passed its
    /// turn on.
    pub async fn wait(&mut self) {
        if let Some(previous) = self.0.as_mut().and_then(|r| r.previous.take()) {
            // A dropped sender also passes the turn on.
            let _ = previous.await;
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let Some(mut reserved) = self.0.take() else {
            return;
        };
        if let Some(done) = reserved.done.take() {
            let _ = done.send(());
        }
        let mut tails = reserved
            .order
            .tails
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Only the most recent reservation of a key is stored; once it has
        // passed its turn on, nobody needs to wait for the key.
        if tails.get(&reserved.key).map(|(id, _)| *id) == Some(reserved.id) {
            tails.remove(&reserved.key);
        }
    }
}

tokio::task_local! {
    static CURRENT: RefCell<Option<Turn>>;
}

/// Runs `work` holding `turn` (after waiting for it): [`mark_queued`] from
/// within `work` passes it on early; otherwise it is passed on when `work`
/// is done.
pub async fn in_turn<F: Future>(mut turn: Turn, work: F) -> F::Output {
    turn.wait().await;
    CURRENT.scope(RefCell::new(Some(turn)), work).await
}

/// Passes the current task's turn (see [`in_turn`]) on to the next message
/// of the conversation. Called once this message's run holds its place in
/// the conversation's own FIFO queue. No-op outside [`in_turn`].
pub fn mark_queued() {
    let turn = CURRENT
        .try_with(|current| current.borrow_mut().take())
        .ok()
        .flatten();
    drop(turn);
}

/// Spawns the handling of `msg` by `handler`, reserving its turn first
/// (synchronously, so spawn order is the order of the conversation).
pub fn spawn_handle(handler: Arc<dyn InboundHandler>, msg: InboundMessage) -> JoinHandle<()> {
    let turn = handler.reserve(&msg);
    tokio::spawn(async move { handler.handle_in_turn(msg, turn).await })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn turns_of_one_key_follow_the_reservation_order() {
        let order = ConversationOrder::new();
        let first = order.reserve("a".into());
        let mut second = order.reserve("a".into());
        let mut other = order.reserve("b".into());
        tokio::time::timeout(Duration::from_millis(50), other.wait())
            .await
            .expect("another key does not wait");
        assert!(
            tokio::time::timeout(Duration::from_millis(50), second.wait())
                .await
                .is_err()
        );
        drop(first);
        tokio::time::timeout(Duration::from_millis(50), second.wait())
            .await
            .expect("the turn was passed on");
        drop((second, other));
        assert_eq!(order.len(), 0);
    }

    #[tokio::test]
    async fn mark_queued_passes_the_turn_on_early() {
        let order = ConversationOrder::new();
        let first = order.reserve("a".into());
        let mut second = order.reserve("a".into());
        let (tx, rx) = oneshot::channel::<()>();
        let task = tokio::spawn(in_turn(first, async move {
            mark_queued();
            let _ = rx.await;
        }));
        tokio::time::timeout(Duration::from_secs(1), second.wait())
            .await
            .expect("passed on before the work finished");
        let _ = tx.send(());
        task.await.unwrap();
        mark_queued(); // outside any turn: no-op
    }
}
