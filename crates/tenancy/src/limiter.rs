//! [`RunLimiter`]: how many runs may execute at once, platform-wide and per
//! billing account (agent-runtime spec "全域併發上限", billing-accounts D7).
//!
//! A run first takes a permit of its tenant's paying account, then a
//! platform permit. Taking the account permit first means requests of an
//! account that is at its own limit wait without holding a platform permit,
//! so they never hold back other accounts. Both semaphores are fair (FIFO).
//! All tenants paid by one account share its gate.
//!
//! An account's limit is its override (`billing_accounts.max_concurrent_runs`)
//! or the platform default. A tenant whose payer cannot be resolved (not in
//! the store) gets a gate of its own with the default limit.
//! [`RunLimiter::refresh`] re-resolves a tenant's payer and applies a changed
//! limit to the live semaphore: raising it admits waiting runs immediately;
//! lowering it retires permits as running runs finish, so no new run starts
//! until the account is below the new limit. A permit holds its gate, so a
//! run that started before the payer changed releases the old account's slot.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use agents_core::{BillingAccountId, TenantId};
use agents_store::Store;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// The per-tenant semaphore and its resizing bookkeeping.
struct Gate {
    sem: Arc<Semaphore>,
    inner: Mutex<GateInner>,
}

struct GateInner {
    limit: usize,
    /// Permits still to retire after the limit was lowered while they were
    /// held.
    debt: usize,
}

impl Gate {
    fn new(limit: usize) -> Self {
        Self {
            sem: Arc::new(Semaphore::new(limit)),
            inner: Mutex::new(GateInner { limit, debt: 0 }),
        }
    }

    fn inner(&self) -> MutexGuard<'_, GateInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_limit(&self, limit: usize) {
        let mut inner = self.inner();
        if limit > inner.limit {
            let grow = limit - inner.limit;
            let repaid = grow.min(inner.debt);
            inner.debt -= repaid;
            self.sem.add_permits(grow - repaid);
        } else if limit < inner.limit {
            let shrink = inner.limit - limit;
            let forgotten = self.sem.forget_permits(shrink);
            inner.debt += shrink - forgotten;
        }
        inner.limit = limit;
    }

    fn limit(&self) -> usize {
        self.inner().limit
    }
}

/// A held slot of a tenant. Dropping it retires the permit instead of
/// returning it when the limit was lowered meanwhile (also when the run is
/// abandoned while still waiting for a platform slot).
struct TenantSlot {
    permit: Option<OwnedSemaphorePermit>,
    gate: Arc<Gate>,
}

impl Drop for TenantSlot {
    fn drop(&mut self) {
        let mut inner = self.gate.inner();
        if inner.debt > 0
            && let Some(permit) = self.permit.take()
        {
            permit.forget();
            inner.debt -= 1;
        }
    }
}

/// Permission to run; dropping it frees both slots.
pub struct RunPermit {
    // Field order: the platform permit is released first.
    _global: OwnedSemaphorePermit,
    _tenant: TenantSlot,
}

/// Whose gate a tenant's runs use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum GateKey {
    Account(BillingAccountId),
    /// A tenant whose payer is unknown.
    Tenant(TenantId),
}

#[derive(Default)]
struct Gates {
    by_key: HashMap<GateKey, Arc<Gate>>,
    /// Resolved payer of each tenant seen so far.
    key_of: HashMap<TenantId, GateKey>,
}

/// Platform-wide and per-account run limits; share it behind an `Arc`.
pub struct RunLimiter {
    store: Store,
    global: Arc<Semaphore>,
    default_per_tenant: usize,
    gates: Mutex<Gates>,
}

impl RunLimiter {
    /// `max_global` runs at once in total, `default_per_tenant` per tenant
    /// without an override (both at least 1).
    pub fn new(store: Store, max_global: usize, default_per_tenant: usize) -> Self {
        Self {
            store,
            global: Arc::new(Semaphore::new(max_global.max(1))),
            default_per_tenant: default_per_tenant.max(1),
            gates: Mutex::new(Gates::default()),
        }
    }

    fn gates(&self) -> MutexGuard<'_, Gates> {
        self.gates.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `tenant`'s gate key and configured limit (account override or the
    /// default) from the store. A store error keeps the cached key and uses
    /// the default limit.
    async fn resolve(&self, tenant: TenantId) -> (GateKey, usize) {
        match self.store.billing().payer(tenant).await {
            Ok(Some(payer)) => (
                GateKey::Account(payer.account.id),
                payer
                    .account
                    .max_concurrent_runs
                    .map_or(self.default_per_tenant, |n| (n as usize).max(1)),
            ),
            Ok(None) => (GateKey::Tenant(tenant), self.default_per_tenant),
            Err(e) => {
                tracing::warn!(tenant = %tenant, error = %e, "cannot read the tenant's concurrency limit; using the default");
                let key = self
                    .gates()
                    .key_of
                    .get(&tenant)
                    .copied()
                    .unwrap_or(GateKey::Tenant(tenant));
                (key, self.default_per_tenant)
            }
        }
    }

    async fn gate(&self, tenant: TenantId) -> Arc<Gate> {
        {
            let gates = self.gates();
            if let Some(g) = gates.key_of.get(&tenant).and_then(|k| gates.by_key.get(k)) {
                return g.clone();
            }
        }
        let (key, limit) = self.resolve(tenant).await;
        let mut gates = self.gates();
        gates.key_of.insert(tenant, key);
        gates
            .by_key
            .entry(key)
            .or_insert_with(|| Arc::new(Gate::new(limit)))
            .clone()
    }

    /// Waits for a slot of `tenant`, then for a platform slot.
    pub async fn acquire(&self, tenant: TenantId) -> RunPermit {
        let gate = self.gate(tenant).await;
        let permit = match gate.sem.clone().acquire_owned().await {
            Ok(p) => p,
            Err(_) => unreachable!("tenant semaphores are never closed"),
        };
        let slot = TenantSlot {
            permit: Some(permit),
            gate,
        };
        let global = match self.global.clone().acquire_owned().await {
            Ok(p) => p,
            Err(_) => unreachable!("the platform semaphore is never closed"),
        };
        RunPermit {
            _global: global,
            _tenant: slot,
        }
    }

    /// Re-resolves `tenant`'s payer and applies its account's limit (the
    /// payer or the account's limit may have changed).
    pub async fn refresh(&self, tenant: TenantId) {
        let (key, limit) = self.resolve(tenant).await;
        self.gates().key_of.insert(tenant, key);
        self.apply(key, limit);
    }

    /// Applies a new limit to the gate `tenant` currently uses (at least 1).
    pub fn set_limit(&self, tenant: TenantId, limit: usize) {
        let key = self
            .gates()
            .key_of
            .get(&tenant)
            .copied()
            .unwrap_or(GateKey::Tenant(tenant));
        self.gates().key_of.insert(tenant, key);
        self.apply(key, limit);
    }

    fn apply(&self, key: GateKey, limit: usize) {
        let limit = limit.max(1);
        let gate = self
            .gates()
            .by_key
            .entry(key)
            .or_insert_with(|| Arc::new(Gate::new(limit)))
            .clone();
        gate.set_limit(limit);
    }

    /// The limit currently applied to `tenant`'s gate, if it has been used.
    pub fn limit(&self, tenant: TenantId) -> Option<usize> {
        let gates = self.gates();
        let key = gates.key_of.get(&tenant)?;
        gates.by_key.get(key).map(|g| g.limit())
    }

    /// Forgets a deleted tenant (runs holding permits finish normally; an
    /// account's gate stays for its other tenants).
    pub fn forget(&self, tenant: TenantId) {
        let mut gates = self.gates();
        gates.key_of.remove(&tenant);
        gates.by_key.remove(&GateKey::Tenant(tenant));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    async fn limiter(global: usize, per_tenant: usize) -> RunLimiter {
        let store = Store::open_in_memory().await.unwrap();
        RunLimiter::new(store, global, per_tenant)
    }

    /// Whether `acquire` completes within a short time.
    async fn admitted(l: &RunLimiter, t: TenantId) -> Option<RunPermit> {
        tokio::time::timeout(Duration::from_millis(50), l.acquire(t))
            .await
            .ok()
    }

    #[tokio::test]
    async fn global_limit_holds_across_tenants() {
        let l = limiter(2, 5).await;
        let (a, b, c) = (TenantId::random(), TenantId::random(), TenantId::random());
        let p1 = admitted(&l, a).await.unwrap();
        let _p2 = admitted(&l, b).await.unwrap();
        assert!(admitted(&l, c).await.is_none());
        drop(p1);
        assert!(admitted(&l, c).await.is_some());
    }

    #[tokio::test]
    async fn a_tenant_at_its_limit_does_not_block_others() {
        let l = limiter(4, 1).await;
        let (a, b) = (TenantId::random(), TenantId::random());
        let pa = admitted(&l, a).await.unwrap();
        // A's second request waits ...
        let l = Arc::new(l);
        let waiting = tokio::spawn({
            let l = l.clone();
            async move { l.acquire(a).await }
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!waiting.is_finished());
        // ... without holding a platform slot: B and others still get in.
        let _pb = admitted(&l, b).await.unwrap();
        let _pc = admitted(&l, TenantId::random()).await.unwrap();
        assert!(!waiting.is_finished());
        // A's first run ends: its second request takes over both slots.
        drop(pa);
        tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn raising_the_limit_admits_waiters() {
        let l = Arc::new(limiter(10, 1).await);
        let t = TenantId::random();
        let _p = admitted(&l, t).await.unwrap();
        let waiting = tokio::spawn({
            let l = l.clone();
            async move { l.acquire(t).await }
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!waiting.is_finished());
        l.set_limit(t, 2);
        tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(l.limit(t), Some(2));
    }

    #[tokio::test]
    async fn lowering_the_limit_retires_held_permits() {
        let l = limiter(10, 3).await;
        let t = TenantId::random();
        let p1 = admitted(&l, t).await.unwrap();
        let p2 = admitted(&l, t).await.unwrap();
        let p3 = admitted(&l, t).await.unwrap();
        l.set_limit(t, 1);
        drop(p1);
        drop(p2);
        // Two finished but the new limit is 1 and one run is still going.
        assert!(admitted(&l, t).await.is_none());
        drop(p3);
        let p4 = admitted(&l, t).await.unwrap();
        assert!(admitted(&l, t).await.is_none());
        // Raising again repays nothing (debt is cleared) and adds one slot.
        l.set_limit(t, 2);
        let _p5 = admitted(&l, t).await.unwrap();
        assert!(admitted(&l, t).await.is_none());
        drop(p4);
    }

    #[tokio::test]
    async fn lower_then_raise_while_held_keeps_the_count_exact() {
        let l = limiter(10, 2).await;
        let t = TenantId::random();
        let p1 = admitted(&l, t).await.unwrap();
        let p2 = admitted(&l, t).await.unwrap();
        l.set_limit(t, 1); // one permit owed
        l.set_limit(t, 3); // repays the debt, adds one
        let p3 = admitted(&l, t).await.unwrap();
        assert!(admitted(&l, t).await.is_none());
        drop((p1, p2, p3));
        let held: Vec<_> = [
            admitted(&l, t).await,
            admitted(&l, t).await,
            admitted(&l, t).await,
        ]
        .into_iter()
        .map(Option::unwrap)
        .collect();
        assert!(admitted(&l, t).await.is_none());
        drop(held);
    }

    #[tokio::test]
    async fn per_tenant_override_comes_from_the_store() {
        let store = Store::open_in_memory().await.unwrap();
        let tenant = store.operator().create_tenant("T", "owner").await.unwrap();
        store
            .operator()
            .set_max_concurrent_runs(tenant.id, Some(2))
            .await
            .unwrap();
        let l = RunLimiter::new(store.clone(), 10, 1);
        let _a = admitted(&l, tenant.id).await.unwrap();
        let _b = admitted(&l, tenant.id).await.unwrap();
        assert!(admitted(&l, tenant.id).await.is_none());
        store
            .operator()
            .set_max_concurrent_runs(tenant.id, None)
            .await
            .unwrap();
        l.refresh(tenant.id).await;
        assert_eq!(l.limit(tenant.id), Some(1));
    }

    #[tokio::test]
    async fn tenants_of_one_account_share_its_limit() {
        let store = Store::open_in_memory().await.unwrap();
        let w1 = store.operator().create_tenant("W1", "p").await.unwrap();
        let w2 = store.operator().create_tenant("W2", "p").await.unwrap();
        let other = store.operator().create_tenant("X", "q").await.unwrap();
        let l = RunLimiter::new(store.clone(), 10, 2);
        let _a = admitted(&l, w1.id).await.unwrap();
        let _b = admitted(&l, w1.id).await.unwrap();
        // W2 is paid by the same account: it waits for W1.
        assert!(admitted(&l, w2.id).await.is_none());
        // Another account is unaffected.
        assert!(admitted(&l, other.id).await.is_some());
    }

    #[tokio::test]
    async fn a_new_payer_applies_to_new_runs() {
        let store = Store::open_in_memory().await.unwrap();
        let op = store.operator();
        let w = op.create_tenant("W", "p").await.unwrap();
        op.create_tenant("Q's", "q").await.unwrap();
        store
            .tenant(w.id)
            .add_member("q", agents_core::TenantRole::Owner)
            .await
            .unwrap();
        let l = RunLimiter::new(store.clone(), 10, 1);
        let held = admitted(&l, w.id).await.unwrap();
        assert!(admitted(&l, w.id).await.is_none());
        let q = agents_store::PersonId::from_stored("q");
        store
            .billing()
            .take_over_payment(w.id, &q)
            .await
            .unwrap()
            .unwrap();
        l.refresh(w.id).await;
        // Q's account has a free slot; the old run still holds P's.
        let _new = admitted(&l, w.id).await.unwrap();
        drop(held);
    }
}
