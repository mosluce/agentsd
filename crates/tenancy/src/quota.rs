//! [`QuotaTracker`]: each tenant's quota state, computed for the billing
//! account that pays for it (usage-metering spec, billing-accounts D6).
//!
//! The quota, the top-up balance and the spend belong to the tenant's
//! paying account and are shared by every tenant it pays for. The spend is
//! the sum of the costs of the platform-source usage records written for the
//! account in its current cycle: calls made with a tenant's own model API key
//! are paid by the tenant and never count (tenant-byok-providers design D7).
//! A tenant may additionally have a per-cycle sub-limit set by the payer.
//!
//! The tracker caches, per account, the current cycle, quota, top-up balance
//! and spend (in total and per tenant), and per tenant its payer and
//! sub-limit:
//!
//! - built on first use per tenant ([`QuotaTracker::state`]) or for every
//!   tenant at startup ([`QuotaTracker::rebuild`]), and again when the
//!   account's cycle has ended (lazily, on the next check; the closed cycle
//!   is settled against the top-up balance first);
//! - incremented by [`QuotaTracker::record`] after every platform-source
//!   usage record (the agent loop never reports tenant-key costs);
//! - reloaded by [`QuotaTracker::refresh_limits`] when the operator changes
//!   the account's quota, top-up or anchor, or the tenant's payer or
//!   sub-limit changes.
//!
//! The callers keep asking about tenants; only this module knows accounts.
//!
//! A tenant is **exhausted** once its account's spend is at least the
//! account's quota plus its top-up balance, or once the tenant's own spend
//! in the cycle reached its sub-limit. When the state cannot be determined
//! (database error, a tenant without a payer) the tenant counts as
//! exhausted: the platform pays for model calls, so the check fails closed.

use std::collections::HashMap;
use std::sync::Arc;

use agents_core::{BillingAccountId, TenantId};
use agents_store::{Store, StoreError};
use chrono::{DateTime, Utc};
use tokio::sync::Mutex;

/// Source of the current time (UTC), replaceable in tests.
pub type Now = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// A tenant's quota state in its paying account's current cycle, in
/// micro-USD.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuotaState {
    /// The account's platform spend this cycle (all its tenants).
    pub spent_micros: u64,
    /// The account's monthly quota.
    pub quota_micros: u64,
    /// The account's settled top-up balance at the start of this cycle
    /// (closed cycles already taken out); this cycle's overflow is not
    /// subtracted.
    pub topup_micros: u64,
    /// This tenant's platform spend this cycle under the account.
    pub tenant_spent_micros: u64,
    /// The payer's per-cycle cap for this tenant.
    pub sublimit_micros: Option<u64>,
    pub account: BillingAccountId,
    pub cycle_start: DateTime<Utc>,
    /// When the account's quota resets next.
    pub cycle_end: DateTime<Utc>,
}

impl QuotaState {
    /// Monthly quota plus top-up balance.
    pub fn available_micros(&self) -> u64 {
        self.quota_micros.saturating_add(self.topup_micros)
    }

    /// The account's spend has reached its quota plus top-up balance.
    pub fn account_exhausted(&self) -> bool {
        self.spent_micros >= self.available_micros()
    }

    /// The tenant's spend this cycle has reached its sub-limit.
    pub fn sublimit_reached(&self) -> bool {
        self.sublimit_micros
            .is_some_and(|cap| self.tenant_spent_micros >= cap)
    }

    /// No new runs and no further model calls for this tenant.
    pub fn exhausted(&self) -> bool {
        self.account_exhausted() || self.sublimit_reached()
    }

    /// The monthly quota is spent but the top-up balance is not.
    pub fn on_topup(&self) -> bool {
        self.spent_micros >= self.quota_micros && !self.account_exhausted()
    }

    /// What is left of the monthly quota plus the top-up balance.
    pub fn remaining_micros(&self) -> u64 {
        self.available_micros().saturating_sub(self.spent_micros)
    }

    /// What is left of the monthly quota alone.
    pub fn monthly_remaining_micros(&self) -> u64 {
        self.quota_micros.saturating_sub(self.spent_micros)
    }

    /// What is left of the top-up balance after this cycle's overflow.
    pub fn topup_remaining_micros(&self) -> u64 {
        let over = self.spent_micros.saturating_sub(self.quota_micros);
        self.topup_micros.saturating_sub(over)
    }
}

#[derive(Debug, Clone)]
struct AccountEntry {
    cycle_start: DateTime<Utc>,
    cycle_end: DateTime<Utc>,
    quota: u64,
    topup: u64,
    spent: u64,
    by_tenant: HashMap<TenantId, u64>,
}

impl AccountEntry {
    fn current(&self, now: DateTime<Utc>) -> bool {
        self.cycle_start <= now && now < self.cycle_end
    }
}

#[derive(Debug, Clone, Copy)]
struct TenantEntry {
    account: BillingAccountId,
    sublimit: Option<u64>,
}

#[derive(Default)]
struct Cache {
    accounts: HashMap<BillingAccountId, AccountEntry>,
    tenants: HashMap<TenantId, TenantEntry>,
}

impl Cache {
    fn state(&self, tenant: TenantId, now: DateTime<Utc>) -> Option<QuotaState> {
        let t = self.tenants.get(&tenant)?;
        let a = self.accounts.get(&t.account)?;
        if !a.current(now) {
            return None;
        }
        Some(QuotaState {
            spent_micros: a.spent,
            quota_micros: a.quota,
            topup_micros: a.topup,
            tenant_spent_micros: a.by_tenant.get(&tenant).copied().unwrap_or(0),
            sublimit_micros: t.sublimit,
            account: t.account,
            cycle_start: a.cycle_start,
            cycle_end: a.cycle_end,
        })
    }
}

/// Per-account cycle spend cache; share it behind an `Arc`.
pub struct QuotaTracker {
    store: Store,
    default_quota_micros: u64,
    now: Now,
    // An async lock: loading an entry reads the store while holding it, so
    // a concurrent `record` cannot slip between the read and the insert.
    cache: Mutex<Cache>,
}

impl QuotaTracker {
    /// `default_quota_micros` applies to accounts without an override.
    pub fn new(store: Store, default_quota_micros: u64) -> Self {
        Self::with_clock(store, default_quota_micros, Arc::new(Utc::now))
    }

    pub fn with_clock(store: Store, default_quota_micros: u64, now: Now) -> Self {
        Self {
            store,
            default_quota_micros,
            now,
            cache: Mutex::new(Cache::default()),
        }
    }

    pub fn default_quota_micros(&self) -> u64 {
        self.default_quota_micros
    }

    /// Rebuilds the cache for every tenant from the store (startup).
    pub async fn rebuild(&self) -> Result<(), StoreError> {
        let now = (self.now)();
        let mut fresh = Cache::default();
        for tenant in self.store.operator().list_tenants().await? {
            let entry = self.load_tenant(tenant.id).await?;
            if let std::collections::hash_map::Entry::Vacant(slot) =
                fresh.accounts.entry(entry.account)
            {
                slot.insert(self.load_account(entry.account, now).await?);
            }
            fresh.tenants.insert(tenant.id, entry);
        }
        *self.cache.lock().await = fresh;
        Ok(())
    }

    async fn load_tenant(&self, tenant: TenantId) -> Result<TenantEntry, StoreError> {
        let payer = self
            .store
            .billing()
            .payer(tenant)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("payer of tenant {tenant}")))?;
        Ok(TenantEntry {
            account: payer.account.id,
            sublimit: payer.sublimit_micros,
        })
    }

    /// Loads an account's current cycle (settling closed cycles first),
    /// quota, top-up balance and spend.
    async fn load_account(
        &self,
        account: BillingAccountId,
        now: DateTime<Utc>,
    ) -> Result<AccountEntry, StoreError> {
        let billing = self.store.billing();
        let info = billing
            .account(account)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("billing account {account}")))?;
        let quota = info
            .monthly_quota_micros
            .unwrap_or(self.default_quota_micros);
        let cycle = billing.current_cycle(account, now).await?;
        billing.settle_closed_cycles(account, now, quota).await?;
        let topup = billing.topup_balance(account).await?.balance_micros;
        let by_tenant: HashMap<TenantId, u64> = billing
            .spend_by_tenant(account, cycle.starts_at, cycle.ends_at)
            .await?
            .into_iter()
            .map(|s| (s.tenant, s.spent_micros))
            .collect();
        Ok(AccountEntry {
            cycle_start: cycle.starts_at,
            cycle_end: cycle.ends_at,
            quota,
            topup,
            spent: by_tenant.values().sum(),
            by_tenant,
        })
    }

    /// `tenant`'s quota state in its account's current cycle (loading the
    /// tenant's payer and the account when missing or from an earlier
    /// cycle).
    pub async fn state(&self, tenant: TenantId) -> Result<QuotaState, StoreError> {
        let now = (self.now)();
        let mut cache = self.cache.lock().await;
        if let Some(state) = cache.state(tenant, now) {
            return Ok(state);
        }
        let entry = match cache.tenants.get(&tenant) {
            Some(e) => *e,
            None => self.load_tenant(tenant).await?,
        };
        cache.tenants.insert(tenant, entry);
        let current = cache
            .accounts
            .get(&entry.account)
            .is_some_and(|a| a.current(now));
        if !current {
            let account = self.load_account(entry.account, now).await?;
            cache.accounts.insert(entry.account, account);
        }
        cache
            .state(tenant, now)
            .ok_or_else(|| StoreError::Corrupt("quota cycle does not contain now".into()))
    }

    /// Whether `tenant` may not start runs or make model calls now. Fails
    /// closed: an unknown state counts as exhausted.
    pub async fn exhausted(&self, tenant: TenantId) -> bool {
        match self.state(tenant).await {
            Ok(state) => state.exhausted(),
            Err(e) => {
                tracing::error!(tenant = %tenant, error = %e, "cannot determine the tenant's quota state; refusing model calls");
                true
            }
        }
    }

    /// Adds the cost of a usage record just stored for `tenant` to its
    /// account. Without a current entry nothing is cached: the next check
    /// loads the spend from the store, which already includes the record.
    pub async fn record(&self, tenant: TenantId, cost_micros: u64) {
        let now = (self.now)();
        let mut cache = self.cache.lock().await;
        let Some(t) = cache.tenants.get(&tenant).copied() else {
            return;
        };
        if let Some(a) = cache.accounts.get_mut(&t.account)
            && a.current(now)
        {
            a.spent = a.spent.saturating_add(cost_micros);
            let mine = a.by_tenant.entry(tenant).or_insert(0);
            *mine = mine.saturating_add(cost_micros);
        }
    }

    /// Reloads `tenant`'s payer and sub-limit and its account's quota,
    /// top-up balance, cycle and spend (`QuotaChanged`: the operator changed
    /// the account, or the tenant's payer or sub-limit changed).
    pub async fn refresh_limits(&self, tenant: TenantId) -> Result<(), StoreError> {
        let now = (self.now)();
        let entry = self.load_tenant(tenant).await?;
        let account = self.load_account(entry.account, now).await?;
        let mut cache = self.cache.lock().await;
        cache.tenants.insert(tenant, entry);
        cache.accounts.insert(entry.account, account);
        Ok(())
    }

    /// Drops a deleted tenant's entry (its account stays for the others).
    pub async fn forget(&self, tenant: TenantId) {
        self.cache.lock().await.tenants.remove(&tenant);
    }
}
