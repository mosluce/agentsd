//! Serializes the find-or-create of one sub-folder.
//!
//! `folder_path` is resolved by looking a folder up and creating it when it
//! is missing. The agent loop runs the tool calls of one model turn
//! concurrently, so two calls naming the same folder could both miss it and
//! each create one, leaving duplicate folders in the user's Drive (with no
//! tool to remove them). Holding a lock per (tenant, agent, parent, name)
//! across the lookup and the create makes the second call see the first
//! call's folder; calls for different folders do not wait on each other.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

/// (tenant id, agent key, parent folder id or `None` for the root, name).
type Key = (String, String, Option<String>, String);

#[derive(Default)]
pub(crate) struct FolderLocks {
    locks: Mutex<HashMap<Key, Weak<AsyncMutex<()>>>>,
}

impl FolderLocks {
    /// Waits for and holds the lock of folder `name` under `parent` for one
    /// agent; it is released when the guard is dropped.
    pub(crate) async fn lock(
        &self,
        tenant: String,
        agent: String,
        parent: Option<&str>,
        name: &str,
    ) -> OwnedMutexGuard<()> {
        let key = (tenant, agent, parent.map(str::to_owned), name.to_owned());
        let lock = {
            let mut map = self.locks.lock().unwrap_or_else(|e| e.into_inner());
            // Drop entries no caller holds any more so the map stays small.
            map.retain(|_, w| w.strong_count() > 0);
            match map.get(&key).and_then(Weak::upgrade) {
                Some(l) => l,
                None => {
                    let l = Arc::new(AsyncMutex::new(()));
                    map.insert(key, Arc::downgrade(&l));
                    l
                }
            }
        };
        lock.lock_owned().await
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.locks.lock().unwrap().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn k(s: &str) -> String {
        s.to_owned()
    }

    #[tokio::test]
    async fn same_folder_is_exclusive() {
        let locks = FolderLocks::default();
        let g = locks.lock(k("t"), k("a"), Some("p"), "x").await;
        let second = tokio::time::timeout(
            Duration::from_millis(50),
            locks.lock(k("t"), k("a"), Some("p"), "x"),
        )
        .await;
        assert!(second.is_err(), "second lock waits while the first is held");
        drop(g);
        let _g2 = locks.lock(k("t"), k("a"), Some("p"), "x").await;
    }

    #[tokio::test]
    async fn different_folders_or_agents_do_not_wait() {
        let locks = FolderLocks::default();
        let _g = locks.lock(k("t"), k("a"), Some("p"), "x").await;
        for (t, a, p, n) in [
            ("t", "a", Some("p"), "y"),
            ("t", "a", Some("q"), "x"),
            ("t", "a", None, "x"),
            ("t", "b", Some("p"), "x"),
            ("u", "a", Some("p"), "x"),
        ] {
            tokio::time::timeout(Duration::from_millis(50), locks.lock(k(t), k(a), p, n))
                .await
                .expect("an unrelated folder is not blocked");
        }
    }

    #[tokio::test]
    async fn released_locks_are_pruned() {
        let locks = FolderLocks::default();
        for i in 0..10 {
            drop(locks.lock(k("t"), k("a"), None, &i.to_string()).await);
        }
        let _g = locks.lock(k("t"), k("a"), None, "last").await;
        assert_eq!(locks.len(), 1);
    }
}
