//! [`OperatorStore`]: the only cross-tenant API (design D3, D8).
//!
//! Used by the operator CLI (tenants, quotas, invites, usage, events) and
//! the console login flow (invite redemption, a user's tenants). Nothing
//! else should hold one.

use std::fmt;
use std::str::FromStr;

use agents_core::{AgentKey, BillingAccountId, TenantId, TenantRole, TenantStatus};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use sqlx::sqlite::SqlitePool;

use crate::crypto::SecretString;
use crate::usage::{UsageSummary, ceil_ts, summary_from_row};
use crate::{Result, StoreError, now, parse_tenant_id, ts};

/// Number of random bytes in an invite code (base64url, no padding: 43 chars).
const INVITE_CODE_BYTES: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tenant {
    pub id: TenantId,
    pub name: String,
    pub status: TenantStatus,
    /// The paying billing account (`None` only before the upgrade ran).
    pub billing_account_id: Option<BillingAccountId>,
    /// The payer's per-cycle cap for this tenant.
    pub cycle_sublimit_micros: Option<u64>,
    /// IANA time zone of the workspace (workspace-timezone D1); `None`:
    /// not set, UTC applies. Validated on write ([`crate::TenantStore::set_timezone`]).
    pub timezone: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
pub(crate) struct TenantRow {
    id: String,
    name: String,
    status: String,
    billing_account_id: Option<String>,
    cycle_sublimit_micros: Option<i64>,
    timezone: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

pub(crate) const TENANT_COLUMNS: &str =
    "id, name, status, billing_account_id, cycle_sublimit_micros, timezone, created_at, updated_at";

impl TryFrom<TenantRow> for Tenant {
    type Error = StoreError;
    fn try_from(r: TenantRow) -> Result<Self> {
        Ok(Self {
            id: parse_tenant_id(&r.id)?,
            name: r.name,
            status: TenantStatus::from_str(&r.status)
                .map_err(|e| StoreError::Corrupt(e.to_string()))?,
            billing_account_id: r
                .billing_account_id
                .as_deref()
                .map(crate::billing::parse_account_id)
                .transpose()?,
            cycle_sublimit_micros: r
                .cycle_sublimit_micros
                .map(|v| {
                    u64::try_from(v).map_err(|_| StoreError::Corrupt("negative sub-limit".into()))
                })
                .transpose()?,
            timezone: r.timezone,
            created_at: r.created_at,
            updated_at: r.updated_at,
        })
    }
}

impl Tenant {
    /// The workspace time zone, parsed (workspace-timezone D1). `None`: not
    /// set, or a stored value that no longer parses (logged; treated as not
    /// set so runs never fail on it).
    pub fn time_zone(&self) -> Option<chrono_tz::Tz> {
        let raw = self.timezone.as_deref()?;
        match raw.parse() {
            Ok(tz) => Some(tz),
            Err(_) => {
                tracing::warn!(tenant = %self.id, timezone = raw, "stored time zone does not parse; using UTC");
                None
            }
        }
    }

    /// IANA name of [`Tenant::time_zone`], `"UTC"` when not set: the
    /// default time zone of new schedules (workspace-timezone D5).
    pub fn time_zone_name(&self) -> &'static str {
        self.time_zone().map_or("UTC", |tz| tz.name())
    }
}

/// A tenant together with a user's role in it (console tenant list).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Membership {
    pub tenant: Tenant,
    pub role: TenantRole,
}

/// The plaintext invite code, returned exactly once at creation.
#[derive(Debug, Clone)]
pub struct CreatedInvite {
    pub id: i64,
    /// base64url (no padding) of 32 random bytes. Only its SHA-256 is stored.
    pub code: SecretString,
    pub expires_at: Option<DateTime<Utc>>,
}

/// An invite as stored (never includes the code).
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Invite {
    pub id: i64,
    pub created_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
    pub used_at: Option<DateTime<Utc>>,
    pub used_by: Option<String>,
    /// The tenant created with it (kept after the tenant is deleted).
    pub tenant_id: Option<String>,
    /// Who created it: a person id, [`INVITE_CREATOR_CLI`], or `None` for
    /// invites from before console-operator-tools.
    pub created_by: Option<String>,
    /// The operator's note (who it is for).
    pub note: Option<String>,
}

/// [`Invite::created_by`] of invites created with `agentsd invite create`.
pub const INVITE_CREATOR_CLI: &str = "cli";
/// Longest invite note, in characters.
pub const MAX_INVITE_NOTE_CHARS: usize = 100;

/// What changed about a tenant, for the daemon's event poller (design D8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TenantEventKind {
    Created,
    Suspended,
    Resumed,
    QuotaChanged,
    ConcurrencyChanged,
    BotChanged,
    Deleted,
    /// A tenant's allowed guilds (own bot) changed (inbound-ingress-split D8).
    GuildsChanged,
    /// Shared-bot guild claims changed (inbound-ingress-split D8).
    SharedGuildsChanged,
}

impl TenantEventKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Suspended => "suspended",
            Self::Resumed => "resumed",
            Self::QuotaChanged => "quota_changed",
            Self::ConcurrencyChanged => "concurrency_changed",
            Self::BotChanged => "bot_changed",
            Self::Deleted => "deleted",
            Self::GuildsChanged => "guilds_changed",
            Self::SharedGuildsChanged => "shared_guilds_changed",
        }
    }

    fn parse(raw: &str) -> Result<Self> {
        Ok(match raw {
            "created" => Self::Created,
            "suspended" => Self::Suspended,
            "resumed" => Self::Resumed,
            "quota_changed" => Self::QuotaChanged,
            "concurrency_changed" => Self::ConcurrencyChanged,
            "bot_changed" => Self::BotChanged,
            "deleted" => Self::Deleted,
            "guilds_changed" => Self::GuildsChanged,
            "shared_guilds_changed" => Self::SharedGuildsChanged,
            other => {
                return Err(StoreError::Corrupt(format!(
                    "unknown tenant event {other:?}"
                )));
            }
        })
    }
}

impl fmt::Display for TenantEventKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantEvent {
    /// Monotonic cursor; pass the last seen id to [`OperatorStore::events_after`].
    pub id: i64,
    pub tenant_id: TenantId,
    pub kind: TenantEventKind,
    pub created_at: DateTime<Utc>,
}

pub(crate) async fn insert_event(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    tid: &str,
    kind: TenantEventKind,
) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "INSERT INTO tenant_events (tenant_id, kind, created_at) VALUES (?, ?, ?) RETURNING id",
    )
    .bind(tid)
    .bind(kind.as_str())
    .bind(now())
    .fetch_one(&mut **tx)
    .await?)
}

fn hash_code(code: &str) -> Vec<u8> {
    Sha256::digest(code.trim().as_bytes()).to_vec()
}

fn validate_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 100 {
        return Err(StoreError::InvalidArgument(
            "tenant name must be 1-100 characters".into(),
        ));
    }
    Ok(name.to_owned())
}

/// Cross-tenant operations. Obtained from [`crate::Store::operator`].
#[derive(Debug, Clone)]
pub struct OperatorStore {
    pub(crate) pool: SqlitePool,
}

impl OperatorStore {
    /// Accounts and identities over the same database.
    pub fn accounts(&self) -> crate::AccountStore {
        crate::AccountStore::new(self.pool.clone())
    }

    pub(crate) fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Creates an active tenant with `owner_user_id` as its owner, in one
    /// transaction.
    pub async fn create_tenant(&self, name: &str, owner_user_id: &str) -> Result<Tenant> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let tenant =
            create_tenant_tx(&mut tx, TenantId::random(), name, Some(owner_user_id)).await?;
        tx.commit().await?;
        Ok(tenant)
    }

    /// Creates the tenant `id` without members if it does not exist yet
    /// (tests and fixtures with well-known ids). Returns the tenant.
    pub async fn ensure_tenant(&self, id: TenantId, name: &str) -> Result<Tenant> {
        let name = validate_name(name)?;
        let tid = id.to_string();
        let at = now();
        let mut tx = crate::begin_write(&self.pool).await?;
        // Insert first (a no-op if it exists) so concurrent callers serialize
        // on the write lock instead of racing between check and insert.
        let done = sqlx::query(
            "INSERT INTO tenants (id, name, status, created_at, updated_at)
             VALUES (?, ?, 'active', ?, ?) ON CONFLICT (id) DO NOTHING",
        )
        .bind(&tid)
        .bind(&name)
        .bind(at)
        .bind(at)
        .execute(&mut *tx)
        .await?;
        if done.rows_affected() > 0 {
            crate::billing::assign_new_tenant_tx(&mut tx, id, None, at).await?;
            insert_event(&mut tx, &tid, TenantEventKind::Created).await?;
        }
        let tenant = get_tenant(&mut *tx, &tid)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("tenant {tid}")))?;
        tx.commit().await?;
        Ok(tenant)
    }

    /// All tenants, in creation order.
    pub async fn list_tenants(&self) -> Result<Vec<Tenant>> {
        let sql = format!("SELECT {TENANT_COLUMNS} FROM tenants ORDER BY created_at, rowid");
        sqlx::query_as::<_, TenantRow>(sqlx::AssertSqlSafe(sql))
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(Tenant::try_from)
            .collect()
    }

    pub async fn tenant(&self, id: TenantId) -> Result<Option<Tenant>> {
        get_tenant(&self.pool, &id.to_string()).await
    }

    /// Suspends an active tenant. Returns false if it does not exist or is
    /// not active. Appends a [`TenantEventKind::Suspended`] event.
    pub async fn suspend(&self, id: TenantId) -> Result<bool> {
        self.transition(
            id,
            TenantStatus::Active,
            TenantStatus::Suspended,
            TenantEventKind::Suspended,
        )
        .await
    }

    /// Resumes a suspended tenant. Returns false if it does not exist or is
    /// not suspended. Appends a [`TenantEventKind::Resumed`] event.
    pub async fn resume(&self, id: TenantId) -> Result<bool> {
        self.transition(
            id,
            TenantStatus::Suspended,
            TenantStatus::Active,
            TenantEventKind::Resumed,
        )
        .await
    }

    /// Marks a tenant as being deleted (runs are refused from now on).
    /// Returns false if it does not exist or is already being deleted.
    pub async fn mark_deleting(&self, id: TenantId) -> Result<bool> {
        let done = sqlx::query(
            "UPDATE tenants SET status = 'deleting', updated_at = ? WHERE id = ? AND status <> 'deleting'",
        )
        .bind(now())
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    async fn transition(
        &self,
        id: TenantId,
        from: TenantStatus,
        to: TenantStatus,
        event: TenantEventKind,
    ) -> Result<bool> {
        let tid = id.to_string();
        let mut tx = crate::begin_write(&self.pool).await?;
        let done = sqlx::query(
            "UPDATE tenants SET status = ?, updated_at = ? WHERE id = ? AND status = ?",
        )
        .bind(to.as_str())
        .bind(now())
        .bind(&tid)
        .bind(from.as_str())
        .execute(&mut *tx)
        .await?;
        if done.rows_affected() == 0 {
            return Ok(false);
        }
        insert_event(&mut tx, &tid, event).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// The billing account paying for tenant `id` (`None` if the tenant
    /// does not exist or has no payer yet).
    pub async fn payer_account(&self, id: TenantId) -> Result<Option<BillingAccountId>> {
        let raw: Option<Option<String>> =
            sqlx::query_scalar("SELECT billing_account_id FROM tenants WHERE id = ?")
                .bind(id.to_string())
                .fetch_optional(&self.pool)
                .await?;
        raw.flatten()
            .as_deref()
            .map(crate::billing::parse_account_id)
            .transpose()
    }

    /// Sets (or with `None` clears) the monthly quota override of the
    /// account paying for tenant `id` (billing-accounts: the quota is the
    /// account's, shared by its tenants). Returns false if the tenant does
    /// not exist or has no payer.
    pub async fn set_monthly_quota(&self, id: TenantId, micros: Option<u64>) -> Result<bool> {
        let Some(account) = self.payer_account(id).await? else {
            return Ok(false);
        };
        crate::BillingStore::new(self.pool.clone())
            .set_monthly_quota(account, micros)
            .await
    }

    /// Sets (or with `None` clears) the concurrent-run limit override (at
    /// least 1) of the account paying for tenant `id`. Returns false if the
    /// tenant does not exist or has no payer.
    pub async fn set_max_concurrent_runs(&self, id: TenantId, runs: Option<u32>) -> Result<bool> {
        if runs == Some(0) {
            return Err(StoreError::InvalidArgument(
                "max concurrent runs must be at least 1".into(),
            ));
        }
        let Some(account) = self.payer_account(id).await? else {
            return Ok(false);
        };
        crate::BillingStore::new(self.pool.clone())
            .set_max_concurrent_runs(account, runs)
            .await
    }

    // ----- invites -----------------------------------------------------

    /// Creates a single-use invite with no creator or note (tests and
    /// older callers); see [`OperatorStore::create_invite_with`].
    pub async fn create_invite(&self, expires_at: Option<DateTime<Utc>>) -> Result<CreatedInvite> {
        self.create_invite_with(expires_at, None, None).await
    }

    /// Creates a single-use invite recording who created it (a person id or
    /// [`INVITE_CREATOR_CLI`]) and an optional note of at most
    /// [`MAX_INVITE_NOTE_CHARS`] characters (trimmed; control characters
    /// refused; blank means none). The returned code is the only copy of
    /// the plaintext; the database keeps its SHA-256.
    pub async fn create_invite_with(
        &self,
        expires_at: Option<DateTime<Utc>>,
        created_by: Option<&str>,
        note: Option<&str>,
    ) -> Result<CreatedInvite> {
        let note = match note.map(str::trim).filter(|n| !n.is_empty()) {
            Some(n)
                if n.chars().count() > MAX_INVITE_NOTE_CHARS || n.chars().any(char::is_control) =>
            {
                return Err(StoreError::InvalidArgument(format!(
                    "an invite note must be at most {MAX_INVITE_NOTE_CHARS} characters, without control characters"
                )));
            }
            other => other,
        };
        let mut bytes = [0u8; INVITE_CODE_BYTES];
        rand::fill(&mut bytes);
        let code = URL_SAFE_NO_PAD.encode(bytes);
        let expires_at = expires_at.map(ts);
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO invites (code_hash, created_at, expires_at, created_by, note)
             VALUES (?, ?, ?, ?, ?) RETURNING id",
        )
        .bind(hash_code(&code))
        .bind(now())
        .bind(expires_at)
        .bind(created_by)
        .bind(note)
        .fetch_one(&self.pool)
        .await?;
        Ok(CreatedInvite {
            id,
            code: SecretString::from(code),
            expires_at,
        })
    }

    /// All invites, newest first (without codes).
    pub async fn list_invites(&self) -> Result<Vec<Invite>> {
        Ok(sqlx::query_as(
            "SELECT id, created_at, expires_at, used_at, used_by, tenant_id, created_by, note
             FROM invites ORDER BY id DESC",
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// Redeems an invite: atomically marks it used and creates the tenant
    /// with `user_id` as owner. An unknown, used or expired code yields
    /// [`StoreError::InvalidInvite`] and creates nothing; of concurrent
    /// redemptions of one code exactly one succeeds.
    pub async fn redeem_invite(
        &self,
        code: &str,
        tenant_name: &str,
        user_id: &str,
    ) -> Result<Tenant> {
        let name = validate_name(tenant_name)?;
        let at = now();
        let mut tx = crate::begin_write(&self.pool).await?;
        // The UPDATE is the first statement, so the transaction holds the
        // write lock before it reads the invite: a concurrent redemption
        // waits and then sees `used_at` set.
        let invite: Option<i64> = sqlx::query_scalar(
            "UPDATE invites SET used_at = ?, used_by = ?
             WHERE code_hash = ? AND used_at IS NULL AND (expires_at IS NULL OR expires_at > ?)
             RETURNING id",
        )
        .bind(at)
        .bind(user_id)
        .bind(hash_code(code))
        .bind(at)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(invite) = invite else {
            return Err(StoreError::InvalidInvite);
        };
        let tenant = create_tenant_tx(&mut tx, TenantId::random(), &name, Some(user_id)).await?;
        sqlx::query("UPDATE invites SET tenant_id = ? WHERE id = ?")
            .bind(tenant.id.to_string())
            .bind(invite)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(tenant)
    }

    /// Tenants `user_id` is a member of (any status), with their role, in
    /// creation order.
    pub async fn tenants_of_user(&self, user_id: &str) -> Result<Vec<Membership>> {
        let sql = format!(
            "SELECT {}, m.role AS role FROM tenants t JOIN tenant_members m ON m.tenant_id = t.id
             WHERE m.user_id = ? ORDER BY t.created_at, t.rowid",
            TENANT_COLUMNS
                .split(", ")
                .map(|c| format!("t.{c}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        #[derive(sqlx::FromRow)]
        struct Row {
            #[sqlx(flatten)]
            tenant: TenantRow,
            role: String,
        }
        sqlx::query_as::<_, Row>(sqlx::AssertSqlSafe(sql))
            .bind(user_id)
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(|r| {
                Ok(Membership {
                    tenant: Tenant::try_from(r.tenant)?,
                    role: TenantRole::from_str(&r.role)
                        .map_err(|e| StoreError::Corrupt(e.to_string()))?,
                })
            })
            .collect()
    }

    // ----- usage -------------------------------------------------------

    /// Sums usage of `tenant` (optionally one agent) in `[from, to)`,
    /// including tenants and agents that were deleted since. Timestamps
    /// have whole-second precision (`to` is rounded up).
    pub async fn usage_summary(
        &self,
        tenant: TenantId,
        agent: Option<AgentKey>,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<UsageSummary> {
        crate::usage::summarize(&self.pool, &tenant.to_string(), agent, from, to).await
    }

    /// Per-agent usage of `tenant` in `[from, to)` (deleted agents included),
    /// sorted by agent key.
    pub async fn usage_by_agent(
        &self,
        tenant: TenantId,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<crate::usage::AgentUsage>> {
        crate::usage::by_agent(&self.pool, &tenant.to_string(), from, to).await
    }

    /// Per-tenant usage in `[from, to)` (deleted tenants included), sorted
    /// by tenant id.
    pub async fn usage_by_tenant(
        &self,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<(TenantId, UsageSummary)>> {
        let rows: Vec<(String, i64, i64, i64, i64, i64, i64)> = sqlx::query_as(
            "SELECT tenant_id, COUNT(*), SUM(input_tokens), SUM(output_tokens),
                    SUM(cache_creation_tokens), SUM(cache_read_tokens), SUM(cost_micros)
             FROM model_usage WHERE created_at >= ? AND created_at < ?
             GROUP BY tenant_id ORDER BY tenant_id",
        )
        .bind(ts(from))
        .bind(ceil_ts(to))
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|(t, c, i, o, cc, cr, cost)| {
                Ok((
                    parse_tenant_id(&t)?,
                    summary_from_row((c, i, o, cc, cr, cost))?,
                ))
            })
            .collect()
    }

    /// Per-tenant cost in micro-USD of calls paid with platform credentials
    /// in `[from, to)` (what counts toward the quota; a tenant's own API key
    /// usage is left out). Tenants without such calls are absent.
    pub async fn platform_spend_by_tenant(
        &self,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<(TenantId, u64)>> {
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT tenant_id, COALESCE(SUM(cost_micros), 0) FROM model_usage
             WHERE created_at >= ? AND created_at < ? AND credential_source = 'platform'
             GROUP BY tenant_id ORDER BY tenant_id",
        )
        .bind(ts(from))
        .bind(ceil_ts(to))
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|(t, cost)| Ok((parse_tenant_id(&t)?, u64::try_from(cost).unwrap_or(0))))
            .collect()
    }

    // ----- events ------------------------------------------------------

    /// Appends an event for `tenant` and returns its id.
    pub async fn append_event(&self, tenant: TenantId, kind: TenantEventKind) -> Result<i64> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let id = insert_event(&mut tx, &tenant.to_string(), kind).await?;
        tx.commit().await?;
        Ok(id)
    }

    /// Events with an id greater than `cursor`, oldest first, at most `limit`.
    pub async fn events_after(&self, cursor: i64, limit: u32) -> Result<Vec<TenantEvent>> {
        let rows: Vec<(i64, String, String, DateTime<Utc>)> = sqlx::query_as(
            "SELECT id, tenant_id, kind, created_at FROM tenant_events
             WHERE id > ? ORDER BY id LIMIT ?",
        )
        .bind(cursor)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|(id, t, kind, created_at)| {
                Ok(TenantEvent {
                    id,
                    tenant_id: parse_tenant_id(&t)?,
                    kind: TenantEventKind::parse(&kind)?,
                    created_at,
                })
            })
            .collect()
    }

    /// The newest event id (0 if there are none): where a freshly started
    /// daemon begins polling.
    pub async fn latest_event_id(&self) -> Result<i64> {
        Ok(
            sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM tenant_events")
                .fetch_one(&self.pool)
                .await?,
        )
    }
}

async fn get_tenant<'e, E>(executor: E, tid: &str) -> Result<Option<Tenant>>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let sql = format!("SELECT {TENANT_COLUMNS} FROM tenants WHERE id = ?");
    sqlx::query_as::<_, TenantRow>(sqlx::AssertSqlSafe(sql))
        .bind(tid)
        .fetch_optional(executor)
        .await?
        .map(Tenant::try_from)
        .transpose()
}

async fn create_tenant_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    id: TenantId,
    name: &str,
    owner: Option<&str>,
) -> Result<Tenant> {
    let name = validate_name(name)?;
    let at = now();
    let tid = id.to_string();
    sqlx::query(
        "INSERT INTO tenants (id, name, status, created_at, updated_at) VALUES (?, ?, 'active', ?, ?)",
    )
    .bind(&tid)
    .bind(&name)
    .bind(at)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    if let Some(owner) = owner {
        sqlx::query(
            "INSERT INTO tenant_members (tenant_id, user_id, role, created_at) VALUES (?, ?, 'owner', ?)",
        )
        .bind(&tid)
        .bind(owner)
        .bind(at)
        .execute(&mut **tx)
        .await?;
        crate::accounts::ensure_member_person(tx, owner, at).await?;
    }
    let account = crate::billing::assign_new_tenant_tx(tx, id, owner, at).await?;
    insert_event(tx, &tid, TenantEventKind::Created).await?;
    Ok(Tenant {
        id,
        name,
        status: TenantStatus::Active,
        billing_account_id: Some(account),
        cycle_sublimit_micros: None,
        timezone: None,
        created_at: at,
        updated_at: at,
    })
}
