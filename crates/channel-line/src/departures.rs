//! Leaving groups whose claim was deleted (design D8; shared-discord-bot D5
//! pattern). The store records every deleted claim as a departure; this
//! leaves each departure whose group is not claimed again and deletes the
//! row. A failed leave keeps the row for the next pass; `NotFound` (the OA
//! was already removed) counts as done.

use std::sync::Arc;
use std::time::Duration;

use agents_store::Store;
use tokio::sync::Notify;

use crate::api::{LineApi, LineApiError};

/// Interval of the background pass (besides wake-ups).
pub const DEPARTURE_INTERVAL: Duration = Duration::from_secs(300);

pub struct Departures {
    store: Store,
    api: Arc<dyn LineApi>,
    wake: Notify,
    /// Serializes passes (the loop and direct calls).
    pass: tokio::sync::Mutex<()>,
}

impl std::fmt::Debug for Departures {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Departures").finish_non_exhaustive()
    }
}

impl Departures {
    pub fn new(store: Store, api: Arc<dyn LineApi>) -> Self {
        Self {
            store,
            api,
            wake: Notify::new(),
            pass: tokio::sync::Mutex::new(()),
        }
    }

    /// Asks the background loop for a pass now (after a release or a tenant
    /// deletion).
    pub fn wake(&self) {
        // Stores a permit when the loop is busy, so the wake is not lost.
        self.wake.notify_one();
    }

    /// One pass; returns the groups left (or found already gone).
    pub async fn process_once(&self) -> Vec<String> {
        let _pass = self.pass.lock().await;
        let operator = self.store.operator();
        let pending = match operator.pending_line_departures().await {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(error = %e, "line: listing departures failed");
                return Vec::new();
            }
        };
        let mut done = Vec::new();
        for group in pending {
            // Claimed again since the listing: keep the OA in the group (the
            // next listing drops the row).
            match operator.line_group_owner(&group).await {
                Ok(None) => {}
                Ok(Some(_)) => continue,
                Err(e) => {
                    tracing::warn!(error = %e, "line: claim lookup before leaving failed");
                    continue;
                }
            }
            match self.api.leave_group(&group).await {
                Ok(()) => {
                    tracing::info!(group = %group, "line: left released group");
                    done.push(group);
                }
                Err(LineApiError::NotFound) => {
                    tracing::info!(group = %group, "line: released group already gone");
                    done.push(group);
                }
                Err(e) => {
                    tracing::warn!(group = %group, error = %e, "line: leaving group failed; retrying later");
                }
            }
        }
        if !done.is_empty()
            && let Err(e) = operator.clear_line_departures(&done).await
        {
            tracing::warn!(error = %e, "line: clearing departures failed");
        }
        done
    }

    /// Runs passes at start, on [`Departures::wake`] and every
    /// [`DEPARTURE_INTERVAL`] until `shutdown` resolves.
    pub async fn run(self: Arc<Self>, shutdown: impl std::future::Future<Output = ()> + Send) {
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                biased;
                () = &mut shutdown => return,
                _ = self.process_once() => {}
            }
            tokio::select! {
                biased;
                () = &mut shutdown => return,
                () = self.wake.notified() => {}
                () = tokio::time::sleep(DEPARTURE_INTERVAL) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Call, FakeLineApi};
    use agents_core::TenantId;
    use agents_store::LineCodeKind;
    use chrono::Utc;

    async fn tenant(store: &Store, name: &str, owner: &str) -> TenantId {
        store
            .operator()
            .create_tenant(name, owner)
            .await
            .unwrap()
            .id
    }

    async fn claim(store: &Store, t: TenantId, by: &str, group: &str) {
        let now = Utc::now();
        let code = store
            .tenant(t)
            .create_line_code(LineCodeKind::Group, by, now)
            .await
            .unwrap()
            .code;
        let r = store
            .operator()
            .redeem_group_code(&code, group, "g", 100, 100, now)
            .await
            .unwrap();
        assert!(matches!(r, agents_store::GroupRedeem::Claimed { .. }));
    }

    fn leaves(api: &FakeLineApi) -> Vec<String> {
        api.calls()
            .into_iter()
            .filter_map(|c| match c {
                Call::LeaveGroup(g) => Some(g),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn deleted_tenant_group_is_left_once_released_group_is_not() {
        let store = Store::open_in_memory().await.unwrap();
        let a = tenant(&store, "a", "o").await;
        let b = tenant(&store, "b", "p").await;
        claim(&store, a, "o", "G1").await;
        claim(&store, b, "p", "G2").await;
        let api = Arc::new(FakeLineApi::new());
        let d = Departures::new(store.clone(), api.clone());
        assert!(d.process_once().await.is_empty());
        // Release: the OA stays.
        assert!(store.tenant(b).release_line_group("G2").await.unwrap());
        assert!(d.process_once().await.is_empty());
        assert!(leaves(&api).is_empty());
        // Tenant deletion: the OA leaves, once.
        store.tenant(a).delete_tenant().await.unwrap();
        assert_eq!(d.process_once().await, ["G1"]);
        assert_eq!(leaves(&api), ["G1"]);
        assert!(d.process_once().await.is_empty());
        assert_eq!(leaves(&api), ["G1"]);
    }

    #[tokio::test]
    async fn not_found_counts_as_done_and_failure_is_retried() {
        let store = Store::open_in_memory().await.unwrap();
        let a = tenant(&store, "a", "o").await;
        claim(&store, a, "o", "Gone").await;
        claim(&store, a, "o", "Fail").await;
        let api = Arc::new(FakeLineApi::new());
        {
            let mut s = api.state.lock().unwrap();
            s.gone_groups.insert("Gone".into());
            s.failing_leaves.insert("Fail".into());
        }
        let d = Departures::new(store.clone(), api.clone());
        // Tenant deletion cascades into departures.
        store.tenant(a).delete_tenant().await.unwrap();
        assert_eq!(d.process_once().await, ["Gone"]);
        assert_eq!(
            store.operator().pending_line_departures().await.unwrap(),
            ["Fail"]
        );
        api.state.lock().unwrap().failing_leaves.clear();
        assert_eq!(d.process_once().await, ["Fail"]);
        assert!(
            store
                .operator()
                .pending_line_departures()
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn reclaimed_group_is_not_left() {
        let store = Store::open_in_memory().await.unwrap();
        let a = tenant(&store, "a", "oa").await;
        let b = tenant(&store, "b", "ob").await;
        claim(&store, a, "oa", "G").await;
        store.tenant(a).delete_tenant().await.unwrap();
        claim(&store, b, "ob", "G").await;
        let api = Arc::new(FakeLineApi::new());
        let d = Departures::new(store.clone(), api.clone());
        assert!(d.process_once().await.is_empty());
        assert!(leaves(&api).is_empty());
    }

    #[tokio::test]
    async fn run_processes_at_start_and_on_wake_until_shutdown() {
        let store = Store::open_in_memory().await.unwrap();
        let a = tenant(&store, "a", "o").await;
        let b = tenant(&store, "b", "p").await;
        claim(&store, a, "o", "G1").await;
        claim(&store, b, "p", "G2").await;
        store.tenant(a).delete_tenant().await.unwrap();
        let api = Arc::new(FakeLineApi::new());
        let d = Arc::new(Departures::new(store.clone(), api.clone()));
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(d.clone().run(async {
            let _ = rx.await;
        }));
        wait_for(|| leaves(&api) == ["G1"]).await;
        store.tenant(b).delete_tenant().await.unwrap();
        d.wake();
        wait_for(|| leaves(&api) == ["G1", "G2"]).await;
        tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("loop stops on shutdown")
            .unwrap();
    }

    async fn wait_for(cond: impl Fn() -> bool) {
        for _ in 0..500 {
            if cond() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("condition not reached");
    }
}
