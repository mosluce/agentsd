//! Billing accounts (billing-accounts design D1–D9).
//!
//! A billing account pays for the platform-credential usage of one or more
//! tenants: it holds the monthly quota override, the concurrent-run limit
//! override, the top-up ledger and the cycle anchor day. Each tenant points
//! at exactly one account (`tenants.billing_account_id`), and each usage row
//! records the account that paid for it when it was written (a trigger, see
//! migration 0036), so changing the payer never moves past usage.
//!
//! Cycles are stored in `billing_cycles` and rolled forward lazily
//! ([`BillingStore::current_cycle`]). A cycle runs from the anchor day at
//! 00:00 UTC to the next anchor day (clamped to the month's last day, see
//! [`next_reset`]).
//!
//! Tenants created without an owner (fixtures, [`crate::OperatorStore::ensure_tenant`])
//! get an account of their own whose owner is the synthetic id
//! `tenant:<tenant id>` and whose anchor is day 1, which reproduces the
//! former per-tenant calendar-month behaviour.

use std::collections::BTreeMap;

use agents_core::{BillingAccountId, TenantId};
use chrono::{DateTime, Datelike, Duration, TimeZone, Utc};
use sqlx::sqlite::SqlitePool;

use crate::accounts::PersonId;
use crate::operator::{TenantEventKind, insert_event};
use crate::quota_ledger::{MAX_QUOTA_NOTE_CHARS, QuotaEntryKind, TopupBalance};
use crate::usage::{ceil_ts, month_start, next_month_start};
use crate::{Result, StoreError, now, parse_tenant_id, ts};

/// Name of the one-time upgrade in `data_upgrades`.
pub const BILLING_UPGRADE: &str = "billing_accounts";

/// Owner id of the account of a tenant that has no owner.
pub fn synthetic_owner(tenant: TenantId) -> String {
    format!("tenant:{tenant}")
}

/// The reset instant of `anchor_day` in the month of (`year`, `month`):
/// that day at 00:00 UTC, or the month's last day when it is shorter.
fn reset_in(year: i32, month: u32, anchor_day: u32) -> DateTime<Utc> {
    let first = Utc
        .with_ymd_and_hms(year, month, 1, 0, 0, 0)
        .single()
        .expect("the first of a month at midnight UTC always exists");
    let last_day = (next_month_start(first) - Duration::days(1)).day();
    first + Duration::days(i64::from(anchor_day.clamp(1, 31).min(last_day)) - 1)
}

/// The first reset strictly after `t` for an account anchored on
/// `anchor_day` (1–31; a day the month lacks means its last day).
pub fn next_reset(t: DateTime<Utc>, anchor_day: u32) -> DateTime<Utc> {
    let this = reset_in(t.year(), t.month(), anchor_day);
    if this > t {
        return this;
    }
    let next = next_month_start(month_start(t));
    reset_in(next.year(), next.month(), anchor_day)
}

/// The last reset at or before `t`.
pub fn last_reset(t: DateTime<Utc>, anchor_day: u32) -> DateTime<Utc> {
    let this = reset_in(t.year(), t.month(), anchor_day);
    if this <= t {
        return this;
    }
    let prev = month_start(month_start(t) - Duration::days(1));
    reset_in(prev.year(), prev.month(), anchor_day)
}

/// A billing account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BillingAccount {
    pub id: BillingAccountId,
    /// A person id, or [`synthetic_owner`] for an ownerless tenant.
    pub owner_person_id: String,
    /// `None`: the platform default.
    pub monthly_quota_micros: Option<u64>,
    /// `None`: the platform default.
    pub max_concurrent_runs: Option<u32>,
    pub cycle_anchor_day: u32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct AccountRow {
    id: String,
    owner_person_id: String,
    monthly_quota_micros: Option<i64>,
    max_concurrent_runs: Option<i64>,
    cycle_anchor_day: i64,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

const ACCOUNT_COLUMNS: &str = "id, owner_person_id, monthly_quota_micros, max_concurrent_runs, \
                               cycle_anchor_day, created_at, updated_at";

pub(crate) fn parse_account_id(raw: &str) -> Result<BillingAccountId> {
    raw.parse()
        .map_err(|e: agents_core::InvalidUuidId| StoreError::Corrupt(e.to_string()))
}

impl TryFrom<AccountRow> for BillingAccount {
    type Error = StoreError;
    fn try_from(r: AccountRow) -> Result<Self> {
        Ok(Self {
            id: parse_account_id(&r.id)?,
            owner_person_id: r.owner_person_id,
            monthly_quota_micros: r
                .monthly_quota_micros
                .map(|v| u64::try_from(v).map_err(|_| StoreError::Corrupt("negative quota".into())))
                .transpose()?,
            max_concurrent_runs: r
                .max_concurrent_runs
                .map(|v| {
                    u32::try_from(v).map_err(|_| StoreError::Corrupt("bad concurrency".into()))
                })
                .transpose()?,
            cycle_anchor_day: u32::try_from(r.cycle_anchor_day)
                .map_err(|_| StoreError::Corrupt("bad anchor day".into()))?,
            created_at: r.created_at,
            updated_at: r.updated_at,
        })
    }
}

/// One quota cycle of an account: `[starts_at, ends_at)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BillingCycle {
    pub starts_at: DateTime<Utc>,
    pub ends_at: DateTime<Utc>,
    /// Top-up taken by the settlement of this (closed) cycle; `None` while
    /// not settled.
    pub settled_micros: Option<i64>,
}

/// A tenant's payer as the quota check needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Payer {
    pub account: BillingAccount,
    /// The payer's per-cycle cap for this tenant.
    pub sublimit_micros: Option<u64>,
}

/// One row of an account's top-up ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BillingLedgerEntry {
    pub id: i64,
    pub kind: QuotaEntryKind,
    pub amount_micros: i64,
    /// Start of the settled cycle (settlements only).
    pub cycle_start: Option<DateTime<Utc>>,
    pub note: Option<String>,
    /// The tenant a row was copied from by the upgrade.
    pub source_tenant_id: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// Why a payer or sub-limit change was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PayerError {
    #[error("only an owner of the workspace can take over paying for it")]
    NotOwner,
    #[error("only the owner of the paying billing account can do this")]
    NotPayer,
    #[error("the workspace does not exist")]
    NoTenant,
}

/// A tenant of an account with its spend in a period.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountTenantSpend {
    pub tenant: TenantId,
    pub spent_micros: u64,
}

/// Outcome of [`BillingStore::upgrade`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpgradeReport {
    /// False when the upgrade had already been done.
    pub ran: bool,
    pub accounts_created: u32,
    pub tenants_assigned: u32,
    pub ledger_rows_copied: u32,
}

/// Billing accounts. Obtained from [`crate::Store::billing`].
#[derive(Debug, Clone)]
pub struct BillingStore {
    pub(crate) pool: SqlitePool,
}

fn to_i64(what: &str, v: u64) -> Result<i64> {
    i64::try_from(v).map_err(|_| StoreError::InvalidArgument(format!("{what} too large")))
}

fn validate_note(note: &str) -> Result<String> {
    let note = note.trim();
    if note.is_empty() || note.chars().count() > MAX_QUOTA_NOTE_CHARS {
        return Err(StoreError::InvalidArgument(format!(
            "a note of 1-{MAX_QUOTA_NOTE_CHARS} characters is required"
        )));
    }
    Ok(note.to_owned())
}

async fn get_account<'e, E>(exec: E, id: &str) -> Result<Option<BillingAccount>>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let sql = format!("SELECT {ACCOUNT_COLUMNS} FROM billing_accounts WHERE id = ?");
    sqlx::query_as::<_, AccountRow>(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(exec)
        .await?
        .map(BillingAccount::try_from)
        .transpose()
}

/// The account owned by `owner`, created (anchored on `at`'s day, first
/// cycle starting that day) when missing. Returns the id and whether it was
/// created.
pub(crate) async fn ensure_account_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    owner: &str,
    at: DateTime<Utc>,
    anchor_day: Option<u32>,
) -> Result<(BillingAccountId, bool)> {
    let existing: Option<String> =
        sqlx::query_scalar("SELECT id FROM billing_accounts WHERE owner_person_id = ?")
            .bind(owner)
            .fetch_optional(&mut **tx)
            .await?;
    if let Some(id) = existing {
        return Ok((parse_account_id(&id)?, false));
    }
    let id = BillingAccountId::random();
    let anchor = anchor_day.unwrap_or_else(|| at.day());
    let start = last_reset(ts(at), anchor);
    let end = next_reset(start, anchor);
    let at = ts(at);
    sqlx::query(
        "INSERT INTO billing_accounts (id, owner_person_id, cycle_anchor_day, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(owner)
    .bind(i64::from(anchor))
    .bind(at)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    sqlx::query("INSERT INTO billing_cycles (account_id, starts_at, ends_at) VALUES (?, ?, ?)")
        .bind(id.to_string())
        .bind(start)
        .bind(end)
        .execute(&mut **tx)
        .await?;
    Ok((id, true))
}

/// Points a newly created tenant at its payer: `owner`'s account, or a new
/// account of its own (anchor day 1) when it has no owner.
pub(crate) async fn assign_new_tenant_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    tenant: TenantId,
    owner: Option<&str>,
    at: DateTime<Utc>,
) -> Result<BillingAccountId> {
    let (account, _) = match owner {
        Some(owner) => ensure_account_tx(tx, owner, at, None).await?,
        None => ensure_account_tx(tx, &synthetic_owner(tenant), at, Some(1)).await?,
    };
    sqlx::query("UPDATE tenants SET billing_account_id = ? WHERE id = ?")
        .bind(account.to_string())
        .bind(tenant.to_string())
        .execute(&mut **tx)
        .await?;
    Ok(account)
}

/// Writes `kinds` events for every tenant paid by `account`.
async fn notify_account_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    account: &str,
    kinds: &[TenantEventKind],
) -> Result<()> {
    let tenants: Vec<String> =
        sqlx::query_scalar("SELECT id FROM tenants WHERE billing_account_id = ?")
            .bind(account)
            .fetch_all(&mut **tx)
            .await?;
    for t in tenants {
        for kind in kinds {
            insert_event(tx, &t, *kind).await?;
        }
    }
    Ok(())
}

async fn is_owner<'e, E>(exec: E, tenant: &str, person: &str) -> Result<bool>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let hit: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM tenant_members WHERE tenant_id = ? AND user_id = ? AND role = 'owner'",
    )
    .bind(tenant)
    .bind(person)
    .fetch_optional(exec)
    .await?;
    Ok(hit.is_some())
}

/// Whether `person` owns the account paying for `tenant` (the paying
/// member: who may not be removed or demoted, tenant-management delta).
pub(crate) async fn is_payer_tx<'e, E>(exec: E, tenant: &str, person: &str) -> Result<bool>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let hit: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM tenants t JOIN billing_accounts a ON a.id = t.billing_account_id
         WHERE t.id = ? AND a.owner_person_id = ?",
    )
    .bind(tenant)
    .bind(person)
    .fetch_optional(exec)
    .await?;
    Ok(hit.is_some())
}

async fn balance_in<'e, E>(exec: E, account: &str) -> Result<i64>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    Ok(sqlx::query_scalar(
        "SELECT COALESCE(SUM(amount_micros), 0) FROM billing_quota_ledger WHERE account_id = ?",
    )
    .bind(account)
    .fetch_one(exec)
    .await?)
}

type CycleRow = (DateTime<Utc>, DateTime<Utc>, Option<i64>);

fn cycle_from((starts_at, ends_at, settled_micros): CycleRow) -> BillingCycle {
    BillingCycle {
        starts_at,
        ends_at,
        settled_micros,
    }
}

impl BillingStore {
    pub(crate) fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    // ----- accounts ----------------------------------------------------

    pub async fn account(&self, id: BillingAccountId) -> Result<Option<BillingAccount>> {
        get_account(&self.pool, &id.to_string()).await
    }

    /// The account owned by `person`, if any.
    pub async fn account_of_person(&self, person: &PersonId) -> Result<Option<BillingAccount>> {
        let sql =
            format!("SELECT {ACCOUNT_COLUMNS} FROM billing_accounts WHERE owner_person_id = ?");
        sqlx::query_as::<_, AccountRow>(sqlx::AssertSqlSafe(sql))
            .bind(person.as_str())
            .fetch_optional(&self.pool)
            .await?
            .map(BillingAccount::try_from)
            .transpose()
    }

    /// All accounts, oldest first.
    pub async fn list_accounts(&self) -> Result<Vec<BillingAccount>> {
        let sql =
            format!("SELECT {ACCOUNT_COLUMNS} FROM billing_accounts ORDER BY created_at, rowid");
        sqlx::query_as::<_, AccountRow>(sqlx::AssertSqlSafe(sql))
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(BillingAccount::try_from)
            .collect()
    }

    /// The tenant's payer, `None` if the tenant does not exist or has no
    /// payer (only before the upgrade ran).
    pub async fn payer(&self, tenant: TenantId) -> Result<Option<Payer>> {
        let row: Option<(Option<String>, Option<i64>)> = sqlx::query_as(
            "SELECT billing_account_id, cycle_sublimit_micros FROM tenants WHERE id = ?",
        )
        .bind(tenant.to_string())
        .fetch_optional(&self.pool)
        .await?;
        let Some((Some(account), sublimit)) = row else {
            return Ok(None);
        };
        let Some(account) = get_account(&self.pool, &account).await? else {
            return Err(StoreError::Corrupt(format!(
                "tenant {tenant} points at a missing billing account"
            )));
        };
        Ok(Some(Payer {
            account,
            sublimit_micros: sublimit.map(|v| u64::try_from(v).unwrap_or(0)),
        }))
    }

    /// Tenants paid by `account`, in creation order (any status).
    pub async fn tenants_of(&self, account: BillingAccountId) -> Result<Vec<TenantId>> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM tenants WHERE billing_account_id = ? ORDER BY created_at, rowid",
        )
        .bind(account.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(|t| parse_tenant_id(t)).collect()
    }

    /// Sets (or clears) the account's monthly quota override and notifies
    /// every tenant it pays for. False if the account does not exist.
    pub async fn set_monthly_quota(
        &self,
        account: BillingAccountId,
        micros: Option<u64>,
    ) -> Result<bool> {
        let value = micros.map(|v| to_i64("quota", v)).transpose()?;
        self.update_account(
            account,
            "UPDATE billing_accounts SET monthly_quota_micros = ?, updated_at = ? WHERE id = ?",
            value,
            &[TenantEventKind::QuotaChanged],
        )
        .await
    }

    /// Sets (or clears) the account's concurrent-run limit override (at
    /// least 1). False if the account does not exist.
    pub async fn set_max_concurrent_runs(
        &self,
        account: BillingAccountId,
        runs: Option<u32>,
    ) -> Result<bool> {
        if runs == Some(0) {
            return Err(StoreError::InvalidArgument(
                "max concurrent runs must be at least 1".into(),
            ));
        }
        self.update_account(
            account,
            "UPDATE billing_accounts SET max_concurrent_runs = ?, updated_at = ? WHERE id = ?",
            runs.map(i64::from),
            &[TenantEventKind::ConcurrencyChanged],
        )
        .await
    }

    async fn update_account(
        &self,
        account: BillingAccountId,
        sql: &'static str,
        value: Option<i64>,
        events: &[TenantEventKind],
    ) -> Result<bool> {
        let aid = account.to_string();
        let mut tx = crate::begin_write(&self.pool).await?;
        let done = sqlx::query(sql)
            .bind(value)
            .bind(now())
            .bind(&aid)
            .execute(&mut *tx)
            .await?;
        if done.rows_affected() == 0 {
            return Ok(false);
        }
        notify_account_tx(&mut tx, &aid, events).await?;
        tx.commit().await?;
        Ok(true)
    }

    // ----- cycles ------------------------------------------------------

    /// The account's cycle containing `at`, rolling stored cycles forward
    /// when `at` is past the newest one. When `at` precedes every stored
    /// cycle (a clock set back, tests) the cycle is computed from the anchor
    /// and not stored.
    pub async fn current_cycle(
        &self,
        account: BillingAccountId,
        at: DateTime<Utc>,
    ) -> Result<BillingCycle> {
        let aid = account.to_string();
        let at = ts(at);
        loop {
            let row: Option<CycleRow> = sqlx::query_as(
                "SELECT starts_at, ends_at, settled_micros FROM billing_cycles
                 WHERE account_id = ? AND starts_at <= ? ORDER BY starts_at DESC LIMIT 1",
            )
            .bind(&aid)
            .bind(at)
            .fetch_optional(&self.pool)
            .await?;
            let anchor = self.anchor(&aid).await?;
            let Some(row) = row else {
                let starts_at = last_reset(at, anchor);
                return Ok(BillingCycle {
                    starts_at,
                    ends_at: next_reset(starts_at, anchor),
                    settled_micros: None,
                });
            };
            let cycle = cycle_from(row);
            if at < cycle.ends_at {
                return Ok(cycle);
            }
            // Roll forward one cycle (idempotent under concurrency).
            let mut tx = crate::begin_write(&self.pool).await?;
            sqlx::query(
                "INSERT OR IGNORE INTO billing_cycles (account_id, starts_at, ends_at) VALUES (?, ?, ?)",
            )
            .bind(&aid)
            .bind(cycle.ends_at)
            .bind(next_reset(cycle.ends_at, anchor))
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
        }
    }

    async fn anchor(&self, aid: &str) -> Result<u32> {
        let anchor: Option<i64> =
            sqlx::query_scalar("SELECT cycle_anchor_day FROM billing_accounts WHERE id = ?")
                .bind(aid)
                .fetch_optional(&self.pool)
                .await?;
        let anchor =
            anchor.ok_or_else(|| StoreError::NotFound(format!("billing account {aid}")))?;
        u32::try_from(anchor).map_err(|_| StoreError::Corrupt("bad anchor day".into()))
    }

    /// The account's stored cycles, newest first (at most `limit`).
    pub async fn cycles(&self, account: BillingAccountId, limit: u32) -> Result<Vec<BillingCycle>> {
        let rows: Vec<CycleRow> = sqlx::query_as(
            "SELECT starts_at, ends_at, settled_micros FROM billing_cycles
             WHERE account_id = ? ORDER BY starts_at DESC LIMIT ?",
        )
        .bind(account.to_string())
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(cycle_from).collect())
    }

    /// Changes the account's anchor day: the cycle containing `at` now ends
    /// at the new anchor's next occurrence after `at` (billing-accounts
    /// spec). False if the account does not exist.
    pub async fn set_anchor(
        &self,
        account: BillingAccountId,
        anchor_day: u32,
        at: DateTime<Utc>,
    ) -> Result<bool> {
        if !(1..=31).contains(&anchor_day) {
            return Err(StoreError::InvalidArgument(
                "the anchor day must be between 1 and 31".into(),
            ));
        }
        if self.account(account).await?.is_none() {
            return Ok(false);
        }
        let current = self.current_cycle(account, at).await?;
        let aid = account.to_string();
        let at = ts(at);
        let mut tx = crate::begin_write(&self.pool).await?;
        sqlx::query(
            "UPDATE billing_accounts SET cycle_anchor_day = ?, updated_at = ? WHERE id = ?",
        )
        .bind(i64::from(anchor_day))
        .bind(now())
        .bind(&aid)
        .execute(&mut *tx)
        .await?;
        // Cycles already rolled past the current one (a later clock read
        // them) follow the old anchor: drop them, they roll again from the
        // new end.
        sqlx::query(
            "DELETE FROM billing_cycles
             WHERE account_id = ? AND starts_at > ? AND settled_micros IS NULL",
        )
        .bind(&aid)
        .bind(current.starts_at)
        .execute(&mut *tx)
        .await?;
        // The current cycle may be computed only (clock before every stored
        // cycle): then there is nothing stored to move.
        sqlx::query("UPDATE billing_cycles SET ends_at = ? WHERE account_id = ? AND starts_at = ?")
            .bind(next_reset(at, anchor_day))
            .bind(&aid)
            .bind(current.starts_at)
            .execute(&mut *tx)
            .await?;
        notify_account_tx(&mut tx, &aid, &[TenantEventKind::QuotaChanged]).await?;
        tx.commit().await?;
        Ok(true)
    }

    // ----- spend -------------------------------------------------------

    /// The account's platform-source spend in `[from, to)`.
    pub async fn spend(
        &self,
        account: BillingAccountId,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<u64> {
        let cost: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(cost_micros), 0) FROM model_usage
             WHERE billing_account_id = ? AND credential_source = 'platform'
               AND created_at >= ? AND created_at < ?",
        )
        .bind(account.to_string())
        .bind(ts(from))
        .bind(ceil_ts(to))
        .fetch_one(&self.pool)
        .await?;
        Ok(u64::try_from(cost).unwrap_or(0))
    }

    /// The account's platform-source spend in `[from, to)` per tenant
    /// (tenants without spend are absent).
    pub async fn spend_by_tenant(
        &self,
        account: BillingAccountId,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<AccountTenantSpend>> {
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT tenant_id, COALESCE(SUM(cost_micros), 0) FROM model_usage
             WHERE billing_account_id = ? AND credential_source = 'platform'
               AND created_at >= ? AND created_at < ?
             GROUP BY tenant_id ORDER BY tenant_id",
        )
        .bind(account.to_string())
        .bind(ts(from))
        .bind(ceil_ts(to))
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|(t, cost)| {
                Ok(AccountTenantSpend {
                    tenant: parse_tenant_id(&t)?,
                    spent_micros: u64::try_from(cost).unwrap_or(0),
                })
            })
            .collect()
    }

    // ----- top-up ledger -----------------------------------------------

    /// Adds a top-up (`> 0`) or a correction (`< 0`) with a required note
    /// and notifies every tenant the account pays for. Returns the entry id
    /// and the new balance, or `None` if the account does not exist. A
    /// correction that would take the balance below 0 is refused.
    pub async fn add_quota_entry(
        &self,
        account: BillingAccountId,
        amount_micros: i64,
        note: &str,
    ) -> Result<Option<(i64, u64)>> {
        let kind = match amount_micros {
            0 => {
                return Err(StoreError::InvalidArgument(
                    "the amount must not be 0".into(),
                ));
            }
            a if a > 0 => QuotaEntryKind::Topup,
            _ => QuotaEntryKind::Adjust,
        };
        let note = validate_note(note)?;
        let aid = account.to_string();
        let mut tx = crate::begin_write(&self.pool).await?;
        if get_account(&mut *tx, &aid).await?.is_none() {
            return Ok(None);
        }
        let balance = balance_in(&mut *tx, &aid).await?;
        let after = balance
            .checked_add(amount_micros)
            .ok_or_else(|| StoreError::InvalidArgument("amount too large".into()))?;
        if after < 0 {
            return Err(StoreError::InvalidArgument(format!(
                "the correction would take the top-up balance below 0 (balance {balance} micro-USD)"
            )));
        }
        let entry: i64 = sqlx::query_scalar(
            "INSERT INTO billing_quota_ledger (account_id, kind, amount_micros, cycle_start, note, created_at)
             VALUES (?, ?, ?, NULL, ?, ?) RETURNING id",
        )
        .bind(&aid)
        .bind(kind.as_str())
        .bind(amount_micros)
        .bind(&note)
        .bind(now())
        .fetch_one(&mut *tx)
        .await?;
        notify_account_tx(&mut tx, &aid, &[TenantEventKind::QuotaChanged]).await?;
        tx.commit().await?;
        Ok(Some((entry, u64::try_from(after).unwrap_or(0))))
    }

    /// The account's ledger, oldest first.
    pub async fn ledger(&self, account: BillingAccountId) -> Result<Vec<BillingLedgerEntry>> {
        type Row = (
            i64,
            String,
            i64,
            Option<DateTime<Utc>>,
            Option<String>,
            Option<String>,
            DateTime<Utc>,
        );
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT id, kind, amount_micros, cycle_start, note, source_tenant_id, created_at
             FROM billing_quota_ledger WHERE account_id = ? ORDER BY id",
        )
        .bind(account.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(
                |(id, kind, amount_micros, cycle_start, note, source_tenant_id, created_at)| {
                    Ok(BillingLedgerEntry {
                        id,
                        kind: QuotaEntryKind::parse(&kind)?,
                        amount_micros,
                        cycle_start,
                        note,
                        source_tenant_id,
                        created_at,
                    })
                },
            )
            .collect()
    }

    /// The account's settled top-up balance.
    pub async fn topup_balance(&self, account: BillingAccountId) -> Result<TopupBalance> {
        let (count, sum): (i64, i64) = sqlx::query_as(
            "SELECT COUNT(*), COALESCE(SUM(amount_micros), 0)
             FROM billing_quota_ledger WHERE account_id = ?",
        )
        .bind(account.to_string())
        .fetch_one(&self.pool)
        .await?;
        Ok(TopupBalance {
            balance_micros: u64::try_from(sum).unwrap_or(0),
            has_entries: count > 0,
        })
    }

    /// Settles every closed, unsettled cycle of the account (ended at or
    /// before `at`): the cycle's platform spend above `quota_micros` is
    /// taken from the top-up balance, at most the balance, once per cycle.
    /// Cycles that ended before the account's first ledger row are marked
    /// settled with nothing taken. Returns the number of settlements that
    /// took from the balance or recorded a zero settlement row.
    pub async fn settle_closed_cycles(
        &self,
        account: BillingAccountId,
        at: DateTime<Utc>,
        quota_micros: u64,
    ) -> Result<u32> {
        let aid = account.to_string();
        let at = ts(at);
        let open: Vec<CycleRow> = sqlx::query_as(
            "SELECT starts_at, ends_at, settled_micros FROM billing_cycles
             WHERE account_id = ? AND settled_micros IS NULL AND ends_at <= ?
             ORDER BY starts_at",
        )
        .bind(&aid)
        .bind(at)
        .fetch_all(&self.pool)
        .await?;
        if open.is_empty() {
            return Ok(0);
        }
        let first: Option<DateTime<Utc>> = sqlx::query_scalar(
            "SELECT MIN(created_at) FROM billing_quota_ledger WHERE account_id = ?",
        )
        .bind(&aid)
        .fetch_one(&self.pool)
        .await?;
        let quota = to_i64("quota", quota_micros).unwrap_or(i64::MAX);
        let mut done = 0;
        for row in open {
            let cycle = cycle_from(row);
            let applies = first.is_some_and(|f| f < cycle.ends_at);
            // Closed cycles' usage no longer changes: sum it outside the
            // transaction.
            let over = if applies {
                let spent = self.spend(account, cycle.starts_at, cycle.ends_at).await?;
                i64::try_from(spent)
                    .unwrap_or(i64::MAX)
                    .saturating_sub(quota)
                    .max(0)
            } else {
                0
            };
            let mut tx = crate::begin_write(&self.pool).await?;
            let taken = if applies {
                let balance = balance_in(&mut *tx, &aid).await?.max(0);
                let taken = over.min(balance);
                let inserted = sqlx::query(
                    "INSERT INTO billing_quota_ledger (account_id, kind, amount_micros, cycle_start, note, created_at)
                     VALUES (?, 'settlement', ?, ?, NULL, ?)
                     ON CONFLICT DO NOTHING",
                )
                .bind(&aid)
                .bind(-taken)
                .bind(cycle.starts_at)
                .bind(now().max(at))
                .execute(&mut *tx)
                .await?
                .rows_affected();
                done += u32::try_from(inserted).unwrap_or(0);
                taken
            } else {
                0
            };
            sqlx::query(
                "UPDATE billing_cycles SET settled_micros = ?, settled_at = ?
                 WHERE account_id = ? AND starts_at = ? AND settled_micros IS NULL",
            )
            .bind(-taken)
            .bind(now().max(at))
            .bind(&aid)
            .bind(cycle.starts_at)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
        }
        Ok(done)
    }

    // ----- payer and sub-limit -----------------------------------------

    /// Makes `person`'s account (created when missing, anchored today) the
    /// payer of `tenant`. Only an owner of the tenant may do this; the
    /// tenant's sub-limit is cleared. Returns the new payer account.
    pub async fn take_over_payment(
        &self,
        tenant: TenantId,
        person: &PersonId,
    ) -> Result<std::result::Result<BillingAccountId, PayerError>> {
        let tid = tenant.to_string();
        let mut tx = crate::begin_write(&self.pool).await?;
        let exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM tenants WHERE id = ?")
            .bind(&tid)
            .fetch_optional(&mut *tx)
            .await?;
        if exists.is_none() {
            return Ok(Err(PayerError::NoTenant));
        }
        if !is_owner(&mut *tx, &tid, person.as_str()).await? {
            return Ok(Err(PayerError::NotOwner));
        }
        let (account, _) = ensure_account_tx(&mut tx, person.as_str(), now(), None).await?;
        sqlx::query(
            "UPDATE tenants SET billing_account_id = ?, cycle_sublimit_micros = NULL, updated_at = ?
             WHERE id = ?",
        )
        .bind(account.to_string())
        .bind(now())
        .bind(&tid)
        .execute(&mut *tx)
        .await?;
        insert_event(&mut tx, &tid, TenantEventKind::QuotaChanged).await?;
        insert_event(&mut tx, &tid, TenantEventKind::ConcurrencyChanged).await?;
        tx.commit().await?;
        Ok(Ok(account))
    }

    /// Sets (or clears) `tenant`'s per-cycle sub-limit; only the owner of
    /// the paying account may.
    pub async fn set_sublimit(
        &self,
        tenant: TenantId,
        person: &PersonId,
        micros: Option<u64>,
    ) -> Result<std::result::Result<(), PayerError>> {
        let value = micros.map(|v| to_i64("sub-limit", v)).transpose()?;
        let tid = tenant.to_string();
        let mut tx = crate::begin_write(&self.pool).await?;
        if !is_payer_tx(&mut *tx, &tid, person.as_str()).await? {
            return Ok(Err(PayerError::NotPayer));
        }
        sqlx::query("UPDATE tenants SET cycle_sublimit_micros = ?, updated_at = ? WHERE id = ?")
            .bind(value)
            .bind(now())
            .bind(&tid)
            .execute(&mut *tx)
            .await?;
        insert_event(&mut tx, &tid, TenantEventKind::QuotaChanged).await?;
        tx.commit().await?;
        Ok(Ok(()))
    }

    // ----- upgrade -----------------------------------------------------

    /// Whether the one-time upgrade has been done.
    pub async fn upgraded(&self) -> Result<bool> {
        let hit: Option<i64> = sqlx::query_scalar("SELECT 1 FROM data_upgrades WHERE name = ?")
            .bind(BILLING_UPGRADE)
            .fetch_optional(&self.pool)
            .await?;
        Ok(hit.is_some())
    }

    /// The one-time upgrade to billing accounts (design D9). Settles every
    /// tenant's closed months under the old rules, then assigns every
    /// tenant without a payer to its earliest owner's account (a synthetic
    /// account for an ownerless tenant), merges overrides (maximum),
    /// creates calendar-month cycles (anchor day 1) back to the earliest
    /// usage, copies the old top-up ledgers and fills in the paying account
    /// of past usage. Runs once; later calls do nothing.
    pub async fn upgrade(
        &self,
        default_quota_micros: u64,
        at: DateTime<Utc>,
    ) -> Result<UpgradeReport> {
        if self.upgraded().await? {
            return Ok(UpgradeReport::default());
        }
        let at = ts(at);
        // 1. Settle closed months under the per-tenant rules (own
        //    transactions; idempotent).
        let legacy: Vec<(String, Option<i64>)> = sqlx::query_as(
            "SELECT t.id, t.monthly_quota_micros FROM tenants t
             WHERE EXISTS (SELECT 1 FROM tenant_quota_ledger l WHERE l.tenant_id = t.id)",
        )
        .fetch_all(&self.pool)
        .await?;
        for (tid, quota) in legacy {
            let quota = quota.map_or(default_quota_micros, |q| u64::try_from(q).unwrap_or(0));
            crate::tenant::TenantStore::new(self.pool.clone(), parse_tenant_id(&tid)?)
                .legacy_settle_quota_months(at, quota)
                .await?;
        }

        let mut report = UpgradeReport {
            ran: true,
            ..UpgradeReport::default()
        };
        let mut tx = crate::begin_write(&self.pool).await?;
        if sqlx::query_scalar::<_, i64>("SELECT 1 FROM data_upgrades WHERE name = ?")
            .bind(BILLING_UPGRADE)
            .fetch_optional(&mut *tx)
            .await?
            .is_some()
        {
            return Ok(UpgradeReport::default());
        }
        // 2. Assign payers.
        let pending: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM tenants WHERE billing_account_id IS NULL ORDER BY created_at, rowid",
        )
        .fetch_all(&mut *tx)
        .await?;
        let mut touched: BTreeMap<String, ()> = BTreeMap::new();
        for tid in &pending {
            let owner: Option<String> = sqlx::query_scalar(
                "SELECT user_id FROM tenant_members WHERE tenant_id = ? AND role = 'owner'
                 ORDER BY created_at, user_id LIMIT 1",
            )
            .bind(tid)
            .fetch_optional(&mut *tx)
            .await?;
            let owner = match owner {
                Some(o) => o,
                None => synthetic_owner(parse_tenant_id(tid)?),
            };
            let (account, created) = ensure_account_tx(&mut tx, &owner, at, Some(1)).await?;
            if created {
                report.accounts_created += 1;
            }
            sqlx::query("UPDATE tenants SET billing_account_id = ? WHERE id = ?")
                .bind(account.to_string())
                .bind(tid)
                .execute(&mut *tx)
                .await?;
            report.tenants_assigned += 1;
            touched.insert(account.to_string(), ());
        }
        for aid in touched.keys() {
            // 3. Merge overrides: the largest of the account's tenants.
            sqlx::query(
                "UPDATE billing_accounts SET
                    monthly_quota_micros = (SELECT MAX(monthly_quota_micros) FROM tenants WHERE billing_account_id = ?1),
                    max_concurrent_runs = (SELECT MAX(max_concurrent_runs) FROM tenants WHERE billing_account_id = ?1)
                 WHERE id = ?1",
            )
            .bind(aid)
            .execute(&mut *tx)
            .await?;
            // 4. Calendar-month cycles back to the earliest usage; closed
            //    ones were settled per tenant above.
            let earliest: Option<DateTime<Utc>> = sqlx::query_scalar(
                "SELECT MIN(u.created_at) FROM model_usage u
                 JOIN tenants t ON t.id = u.tenant_id WHERE t.billing_account_id = ?",
            )
            .bind(aid)
            .fetch_one(&mut *tx)
            .await?;
            let current = month_start(at);
            let mut month = earliest.map_or(current, month_start).min(current);
            while month < current {
                sqlx::query(
                    "INSERT OR IGNORE INTO billing_cycles (account_id, starts_at, ends_at, settled_micros, settled_at)
                     VALUES (?, ?, ?, 0, ?)",
                )
                .bind(aid)
                .bind(month)
                .bind(next_month_start(month))
                .bind(at)
                .execute(&mut *tx)
                .await?;
                month = next_month_start(month);
            }
        }
        // 5. Copy the old ledgers (tenants that still exist).
        type LegacyRow = (
            String,
            String,
            String,
            i64,
            Option<String>,
            Option<String>,
            DateTime<Utc>,
        );
        let rows: Vec<LegacyRow> = sqlx::query_as(
            "SELECT t.billing_account_id, l.tenant_id, l.kind, l.amount_micros, l.month, l.note, l.created_at
             FROM tenant_quota_ledger l JOIN tenants t ON t.id = l.tenant_id
             WHERE t.billing_account_id IS NOT NULL ORDER BY l.id",
        )
        .fetch_all(&mut *tx)
        .await?;
        for (aid, tid, kind, amount, month, note, created_at) in rows {
            let cycle_start = month.as_deref().map(parse_month).transpose()?;
            sqlx::query(
                "INSERT INTO billing_quota_ledger
                    (account_id, kind, amount_micros, cycle_start, note, source_tenant_id, created_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&aid)
            .bind(&kind)
            .bind(amount)
            .bind(cycle_start)
            .bind(note)
            .bind(&tid)
            .bind(created_at)
            .execute(&mut *tx)
            .await?;
            report.ledger_rows_copied += 1;
        }
        // 6. Past usage: the account that pays for the tenant now.
        sqlx::query(
            "UPDATE model_usage SET billing_account_id =
                (SELECT billing_account_id FROM tenants WHERE id = model_usage.tenant_id)
             WHERE billing_account_id IS NULL",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query("INSERT INTO data_upgrades (name, done_at) VALUES (?, ?)")
            .bind(BILLING_UPGRADE)
            .bind(at)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(report)
    }
}

/// `YYYY-MM` → start of that UTC month.
fn parse_month(label: &str) -> Result<DateTime<Utc>> {
    let bad = || StoreError::Corrupt(format!("bad ledger month {label:?}"));
    let (y, m) = label.split_once('-').ok_or_else(bad)?;
    let y: i32 = y.parse().map_err(|_| bad())?;
    let m: u32 = m.parse().map_err(|_| bad())?;
    Utc.with_ymd_and_hms(y, m, 1, 0, 0, 0)
        .single()
        .ok_or_else(bad)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(y: i32, m: u32, day: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, day, 0, 0, 0).unwrap()
    }

    #[test]
    fn next_reset_mid_month() {
        assert_eq!(next_reset(d(2026, 11, 20), 15), d(2026, 12, 15));
        assert_eq!(next_reset(d(2026, 11, 14), 15), d(2026, 11, 15));
        // Exactly at a reset: the next one.
        assert_eq!(next_reset(d(2026, 11, 15), 15), d(2026, 12, 15));
    }

    #[test]
    fn month_end_anchor_clamps() {
        assert_eq!(next_reset(d(2027, 1, 31), 31), d(2027, 2, 28));
        assert_eq!(next_reset(d(2028, 1, 31), 31), d(2028, 2, 29));
        assert_eq!(next_reset(d(2027, 2, 28), 31), d(2027, 3, 31));
        assert_eq!(next_reset(d(2027, 4, 1), 31), d(2027, 4, 30));
    }

    #[test]
    fn year_boundary() {
        assert_eq!(next_reset(d(2026, 12, 20), 15), d(2027, 1, 15));
        assert_eq!(last_reset(d(2027, 1, 10), 15), d(2026, 12, 15));
        assert_eq!(next_reset(d(2026, 12, 1), 1), d(2027, 1, 1));
    }

    #[test]
    fn last_reset_is_at_or_before() {
        assert_eq!(last_reset(d(2026, 11, 15), 15), d(2026, 11, 15));
        assert_eq!(last_reset(d(2026, 11, 20), 15), d(2026, 11, 15));
        assert_eq!(last_reset(d(2027, 3, 5), 31), d(2027, 2, 28));
    }

    #[test]
    fn month_labels() {
        assert_eq!(parse_month("2026-10").unwrap(), d(2026, 10, 1));
        assert!(parse_month("2026").is_err());
    }

    /// billing-accounts「升級時歸戶」: tenants created before the upgrade
    /// (no payer, overrides and ledgers on the tenant) are merged per
    /// earliest owner.
    #[tokio::test]
    async fn upgrade_assigns_and_merges_once() {
        use agents_core::TenantRole;
        let store = crate::Store::open_in_memory().await.unwrap();
        let op = store.operator();
        let w1 = op.create_tenant("W1", "p").await.unwrap().id;
        let w2 = op.create_tenant("W2", "p").await.unwrap().id;
        let w3 = op.create_tenant("W3", "q").await.unwrap().id;
        // W3 has two owners; Q became owner first.
        store
            .tenant(w3)
            .add_member("r", TenantRole::Owner)
            .await
            .unwrap();
        let lone = op
            .ensure_tenant(TenantId::random(), "Lone")
            .await
            .unwrap()
            .id;
        let pool = store.pool();
        // Back to the pre-upgrade shape.
        for sql in [
            "UPDATE tenants SET billing_account_id = NULL",
            "UPDATE model_usage SET billing_account_id = NULL",
            "DELETE FROM billing_cycles",
            "DELETE FROM billing_accounts",
        ] {
            sqlx::query(sql).execute(pool).await.unwrap();
        }
        sqlx::query(
            "UPDATE tenants SET monthly_quota_micros = 30, max_concurrent_runs = 3 WHERE id = ?",
        )
        .bind(w2.to_string())
        .execute(pool)
        .await
        .unwrap();
        for (t, amount) in [(w1, 5_i64), (w2, 7)] {
            sqlx::query(
                "INSERT INTO tenant_quota_ledger (tenant_id, kind, amount_micros, month, note, created_at)
                 VALUES (?, 'topup', ?, NULL, 'legacy', ?)",
            )
            .bind(t.to_string())
            .bind(amount)
            .bind(crate::now())
            .execute(pool)
            .await
            .unwrap();
        }

        let billing = store.billing();
        let now = Utc::now();
        let report = billing.upgrade(10, now).await.unwrap();
        assert!(report.ran);
        assert_eq!(report.tenants_assigned, 4);
        assert_eq!(report.accounts_created, 3);
        assert_eq!(report.ledger_rows_copied, 2);

        let p = billing
            .account_of_person(&PersonId::from_stored("p"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(p.cycle_anchor_day, 1);
        assert_eq!(p.monthly_quota_micros, Some(30), "largest override");
        assert_eq!(p.max_concurrent_runs, Some(3));
        assert_eq!(billing.tenants_of(p.id).await.unwrap(), [w1, w2]);
        assert_eq!(
            billing.topup_balance(p.id).await.unwrap().balance_micros,
            12
        );
        assert!(
            billing
                .ledger(p.id)
                .await
                .unwrap()
                .iter()
                .all(|e| e.source_tenant_id.is_some()),
            "copied rows name their tenant"
        );
        let cycle = billing.current_cycle(p.id, now).await.unwrap();
        assert_eq!(cycle.starts_at, month_start(now));
        // The earliest owner pays for W3.
        let w3_payer = billing.payer(w3).await.unwrap().unwrap();
        assert_eq!(w3_payer.account.owner_person_id, "q");
        // An ownerless tenant gets an account of its own.
        let lone_payer = billing.payer(lone).await.unwrap().unwrap();
        assert_eq!(lone_payer.account.owner_person_id, synthetic_owner(lone));

        // Once only.
        assert!(!billing.upgrade(10, now).await.unwrap().ran);
        assert_eq!(billing.list_accounts().await.unwrap().len(), 3);
    }
}
