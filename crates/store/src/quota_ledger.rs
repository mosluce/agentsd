//! Tenant top-up ledger (tenant-quota-topup design D1–D4).
//!
//! A tenant's top-up balance is the sum of its ledger rows: operator
//! top-ups (positive), operator corrections (negative) and monthly
//! settlements (zero or negative). Rows are only ever inserted.
//!
//! During a month nothing is written: the tenant's spend above its monthly
//! quota is taken from the balance on the fly by the quota check. Once a
//! UTC month has ended, [`TenantStore::settle_quota_months`] records how much
//! of the balance that month used (at most the balance), once per month.

use agents_core::TenantId;
use chrono::{DateTime, Datelike, Utc};

use crate::model_keys::CredentialSource;
use crate::operator::OperatorStore;
use crate::tenant::TenantStore;
use crate::usage::{month_start, next_month_start, summarize_filtered};
use crate::{Result, StoreError, now};

/// Longest operator note on a top-up or correction, in characters.
pub const MAX_QUOTA_NOTE_CHARS: usize = 200;

/// What a ledger row records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaEntryKind {
    /// Operator top-up (positive amount).
    Topup,
    /// Operator correction (negative amount).
    Adjust,
    /// A closed month's spend above the monthly quota (zero or negative).
    Settlement,
}

impl QuotaEntryKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Topup => "topup",
            Self::Adjust => "adjust",
            Self::Settlement => "settlement",
        }
    }

    pub(crate) fn parse(raw: &str) -> Result<Self> {
        match raw {
            "topup" => Ok(Self::Topup),
            "adjust" => Ok(Self::Adjust),
            "settlement" => Ok(Self::Settlement),
            other => Err(StoreError::Corrupt(format!(
                "unknown quota ledger kind `{other}`"
            ))),
        }
    }
}

/// One ledger row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaLedgerEntry {
    pub id: i64,
    pub kind: QuotaEntryKind,
    /// Signed micro-USD.
    pub amount_micros: i64,
    /// `YYYY-MM` of a settlement.
    pub month: Option<String>,
    /// Operator note of a top-up or correction.
    pub note: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// A tenant's settled top-up balance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TopupBalance {
    /// Sum of the ledger, never below 0.
    pub balance_micros: u64,
    /// Whether the tenant has any ledger row (ever topped up).
    pub has_entries: bool,
}

/// `YYYY-MM` of the UTC month containing `at`.
pub fn month_label(at: DateTime<Utc>) -> String {
    format!("{:04}-{:02}", at.year(), at.month())
}

async fn balance_in<'e, E>(exec: E, tid: &str) -> Result<i64>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    Ok(sqlx::query_scalar(
        "SELECT COALESCE(SUM(amount_micros), 0) FROM tenant_quota_ledger WHERE tenant_id = ?",
    )
    .bind(tid)
    .fetch_one(exec)
    .await?)
}

impl OperatorStore {
    /// Adds a top-up (`amount_micros > 0`) or a correction (`< 0`) to
    /// tenant `id`'s ledger with a required note, and notifies the platform
    /// (`QuotaChanged`) in the same transaction. Returns the new balance, or
    /// `None` if the tenant does not exist. A correction that would take the
    /// balance below 0 is refused.
    pub async fn add_quota_entry(
        &self,
        id: TenantId,
        amount_micros: i64,
        note: &str,
    ) -> Result<Option<u64>> {
        Ok(self
            .add_quota_entry_recorded(id, amount_micros, note)
            .await?
            .map(|(_, balance)| balance))
    }

    /// Like [`OperatorStore::add_quota_entry`], also returning the new
    /// ledger entry's id (for the console's security event,
    /// console-operator-tools D6): `Some((entry id, balance))`.
    pub async fn add_quota_entry_recorded(
        &self,
        id: TenantId,
        amount_micros: i64,
        note: &str,
    ) -> Result<Option<(i64, u64)>> {
        // billing-accounts: top-ups belong to the account paying for the
        // tenant.
        let Some(account) = self.payer_account(id).await? else {
            return Ok(None);
        };
        crate::BillingStore::new(self.pool.clone())
            .add_quota_entry(account, amount_micros, note)
            .await
    }
}

impl TenantStore {
    /// The account paying for this tenant.
    async fn payer_id(&self) -> Result<Option<agents_core::BillingAccountId>> {
        crate::OperatorStore::new(self.pool.clone())
            .payer_account(self.tenant_id)
            .await
    }

    /// The top-up ledger of the account paying for this tenant, oldest
    /// first (billing-accounts: the ledger is the account's). A settlement's
    /// `month` is the `YYYY-MM` of its cycle's start.
    pub async fn quota_ledger(&self) -> Result<Vec<QuotaLedgerEntry>> {
        let Some(account) = self.payer_id().await? else {
            return Ok(Vec::new());
        };
        Ok(crate::BillingStore::new(self.pool.clone())
            .ledger(account)
            .await?
            .into_iter()
            .map(|e| QuotaLedgerEntry {
                id: e.id,
                kind: e.kind,
                amount_micros: e.amount_micros,
                month: e.cycle_start.map(month_label),
                note: e.note,
                created_at: e.created_at,
            })
            .collect())
    }

    /// The settled top-up balance of the account paying for this tenant.
    pub async fn topup_balance(&self) -> Result<TopupBalance> {
        let Some(account) = self.payer_id().await? else {
            return Ok(TopupBalance::default());
        };
        crate::BillingStore::new(self.pool.clone())
            .topup_balance(account)
            .await
    }

    /// Settles the closed cycles (up to `now`) of the account paying for
    /// this tenant against `quota_micros`; see
    /// [`crate::BillingStore::settle_closed_cycles`]. Returns the number of
    /// settlement rows written.
    pub async fn settle_quota_months(&self, now: DateTime<Utc>, quota_micros: u64) -> Result<u32> {
        let Some(account) = self.payer_id().await? else {
            return Ok(0);
        };
        let billing = crate::BillingStore::new(self.pool.clone());
        billing.current_cycle(account, now).await?;
        billing
            .settle_closed_cycles(account, now, quota_micros)
            .await
    }

    /// The tenant's pre-upgrade top-up balance (sum of the frozen
    /// `tenant_quota_ledger`), for `agentsd billing verify-upgrade`.
    pub async fn legacy_topup_balance(&self) -> Result<i64> {
        balance_in(&self.pool, &self.tid).await
    }

    /// Legacy per-tenant settlement, used only by the billing upgrade
    /// (billing-accounts D9) before the ledger moves to accounts.
    ///
    /// Settles every closed UTC month (before the one containing `now`)
    /// from the month of this tenant's first ledger row on that is not
    /// settled yet: the month's platform spend above `quota_micros` is taken
    /// from the balance, at most the balance. Idempotent (one settlement per
    /// month, enforced by a unique index). A tenant without ledger rows is
    /// left untouched. Returns the number of months settled by this call.
    pub(crate) async fn legacy_settle_quota_months(
        &self,
        now: DateTime<Utc>,
        quota_micros: u64,
    ) -> Result<u32> {
        let first: Option<DateTime<Utc>> = sqlx::query_scalar(
            "SELECT MIN(created_at) FROM tenant_quota_ledger WHERE tenant_id = ?",
        )
        .bind(&self.tid)
        .fetch_one(&self.pool)
        .await?;
        let Some(first) = first else {
            return Ok(0);
        };
        let current = month_start(now);
        let mut month = month_start(first);
        if month >= current {
            return Ok(0);
        }
        let settled: Vec<String> = sqlx::query_scalar(
            "SELECT month FROM tenant_quota_ledger WHERE tenant_id = ? AND kind = 'settlement'",
        )
        .bind(&self.tid)
        .fetch_all(&self.pool)
        .await?;
        let quota = i64::try_from(quota_micros).unwrap_or(i64::MAX);
        let mut done = 0;
        while month < current {
            let label = month_label(month);
            if !settled.contains(&label) {
                // Past months' usage no longer changes: sum it outside the
                // transaction.
                let spent = summarize_filtered(
                    &self.pool,
                    &self.tid,
                    None,
                    Some(CredentialSource::Platform),
                    month,
                    next_month_start(month),
                )
                .await?
                .cost_micros;
                let over = i64::try_from(spent)
                    .unwrap_or(i64::MAX)
                    .saturating_sub(quota)
                    .max(0);
                let mut tx = crate::begin_write(&self.pool).await?;
                let balance = balance_in(&mut *tx, &self.tid).await?.max(0);
                let taken = over.min(balance);
                let inserted = sqlx::query(
                    "INSERT INTO tenant_quota_ledger (tenant_id, kind, amount_micros, month, note, created_at)
                     VALUES (?, 'settlement', ?, ?, NULL, ?)
                     ON CONFLICT DO NOTHING",
                )
                .bind(&self.tid)
                .bind(-taken)
                .bind(&label)
                .bind(now_or(now))
                .execute(&mut *tx)
                .await?
                .rows_affected();
                tx.commit().await?;
                done += u32::try_from(inserted).unwrap_or(0);
            }
            month = next_month_start(month);
        }
        Ok(done)
    }
}

/// Settlement timestamp: the wall clock, unless the caller's clock is ahead
/// of it (tests simulate later months).
fn now_or(clock: DateTime<Utc>) -> DateTime<Utc> {
    now().max(crate::ts(clock))
}
