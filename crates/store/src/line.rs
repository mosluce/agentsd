//! Platform shared LINE official account (line-shared-oa D7/D8): group
//! claims, owners' linked LINE accounts, one-time claim / link codes with
//! their attempt lockout, push usage and the groups the OA must leave.
//!
//! Codes are generated here and only their SHA-256 (of the normalized
//! form) is stored. Every time-dependent call takes `now`, so tests control
//! expiry and lockout.

use agents_core::{AgentKey, TenantId};
use chrono::{DateTime, Duration, Utc};
use sha2::{Digest, Sha256};
use sqlx::SqliteConnection;

use crate::operator::OperatorStore;
use crate::tenant::TenantStore;
use crate::{Result, StoreError, is_unique_violation, parse_agent_key, parse_tenant_id, ts};

/// Lifetime of a claim or link code.
pub const LINE_CODE_TTL: Duration = Duration::minutes(10);
/// Consecutive failed code attempts of one subject before the lockout.
pub const LINE_CODE_MAX_FAILURES: i64 = 5;
/// Length of the lockout after [`LINE_CODE_MAX_FAILURES`] failures.
pub const LINE_CODE_LOCKOUT: Duration = Duration::minutes(15);
/// Alphabet of codes: no `0/O`, `1/I/L`, `U/V` look-alikes (29 symbols; 8 of them give about 39 bits).
pub const LINE_CODE_ALPHABET: &[u8] = b"23456789ABCDEFGHJKMNPQRSTWXYZ";
/// Number of symbols in a code, shown as `XXXX-XXXX`.
pub const LINE_CODE_LEN: usize = 8;

/// What a one-time code does when redeemed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineCodeKind {
    /// Claims the LINE group it is posted in for the code's tenant. (The
    /// 1:1 `link` codes were retired by console-line-login; LINE accounts
    /// are now identities of persons.)
    Group,
}

impl LineCodeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Group => "group",
        }
    }
}

/// A freshly created code: the plaintext is shown once (console) and never
/// stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedLineCode {
    /// Display form `XXXX-XXXX`.
    pub code: String,
    pub expires_at: DateTime<Utc>,
}

/// Normalizes user input to the stored form: ASCII uppercase, separators
/// (`-`, spaces) removed. `None` unless the result is exactly
/// [`LINE_CODE_LEN`] symbols of [`LINE_CODE_ALPHABET`]. Used both to hash
/// codes and to recognize a code in a chat message.
pub fn normalize_line_code(input: &str) -> Option<String> {
    let s: String = input
        .chars()
        .filter(|c| !matches!(c, '-' | ' ' | '\u{3000}'))
        .map(|c| c.to_ascii_uppercase())
        .collect();
    (s.len() == LINE_CODE_LEN && s.bytes().all(|b| LINE_CODE_ALPHABET.contains(&b))).then_some(s)
}

/// The group trigger keyword of a tenant that never set one.
pub const DEFAULT_LINE_KEYWORD: &str = "oma";
/// Maximum length of a trigger keyword, in `char`s.
pub const LINE_KEYWORD_MAX_CHARS: usize = 16;

/// Why a trigger keyword was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum KeywordError {
    #[error("the keyword is empty")]
    Empty,
    #[error("the keyword is longer than {LINE_KEYWORD_MAX_CHARS} characters")]
    TooLong,
    #[error("the keyword contains whitespace or control characters")]
    Whitespace,
    #[error("the keyword starts with `@` or `/`")]
    ReservedPrefix,
}

/// Validates a group trigger keyword (line-group-keyword-trigger D2) and
/// returns it trimmed: 1 to [`LINE_KEYWORD_MAX_CHARS`] chars, no whitespace
/// or control characters, not starting with `@` or `/`.
pub fn validate_line_keyword(input: &str) -> std::result::Result<String, KeywordError> {
    let k = input.trim();
    if k.is_empty() {
        return Err(KeywordError::Empty);
    }
    if k.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(KeywordError::Whitespace);
    }
    if k.starts_with('@') || k.starts_with('/') {
        return Err(KeywordError::ReservedPrefix);
    }
    if k.chars().count() > LINE_KEYWORD_MAX_CHARS {
        return Err(KeywordError::TooLong);
    }
    Ok(k.to_owned())
}

/// A LINE group claimed by a tenant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineGroupClaim {
    pub group_id: String,
    pub group_name: String,
    /// Discord user id of the member who created the claim code.
    pub claimed_by: String,
    pub claimed_at: DateTime<Utc>,
    /// Who may change skills from this group (line-group-skill-edit-mode D1).
    pub skill_edits: SkillEditMode,
}

/// Who may change the bound agent's skills through chat in a claimed LINE
/// group (line-group-skill-edit-mode D1). Stored in
/// `line_group_claims.skill_edits`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum SkillEditMode {
    /// Only a linked LINE account whose member is an owner (default).
    #[default]
    OwnerOnly,
    /// Anyone in the group, linked or not.
    Auto,
}

impl SkillEditMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OwnerOnly => "owner_only",
            Self::Auto => "auto",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "owner_only" => Some(Self::OwnerOnly),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }
}

/// A LINE user id bound to a person (console-line-login: a LINE identity).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineIdentity {
    pub line_user_id: String,
    /// The person (account) the LINE account is bound to.
    pub person_id: crate::PersonId,
    /// LINE display name at the last sign-in or binding.
    pub display_name: String,
    pub bound_at: DateTime<Utc>,
}

/// Result of [`OperatorStore::redeem_group_code`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupRedeem {
    /// The group is now claimed by `tenant`; the code is consumed.
    Claimed { tenant: TenantId },
    /// The code's tenant already holds the group; the code is consumed.
    AlreadyOwned { tenant: TenantId },
    /// Another tenant holds the group. The code stays usable; carries no
    /// information about the holder.
    TakenByOther,
    /// The code's tenant is at its per-tenant limit; the code stays usable.
    TenantLimit { tenant: TenantId },
    /// The platform is at `max_total`; the code stays usable.
    Capacity,
    /// Unknown, expired or used code, a `link` code, or a code whose tenant
    /// is not active. Counts as a failed attempt.
    Invalid,
    /// The group is locked out after too many failures; nothing checked.
    Locked,
}

/// Why a push was needed (usage-metering "LINE push 用量記錄").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinePushReason {
    /// A run finished after the reply window (or the reply was refused).
    RunTimeout,
    Schedule,
    Proposal,
    /// Platform notices that had no usable reply token.
    System,
}

impl LinePushReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RunTimeout => "run_timeout",
            Self::Schedule => "schedule",
            Self::Proposal => "proposal",
            Self::System => "system",
        }
    }
}

/// Recipient kind of a push.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineTargetKind {
    Group,
    User,
}

impl LineTargetKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Group => "group",
            Self::User => "user",
        }
    }
}

/// One push request to record. Holds no LINE ids and no content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewLinePush {
    pub agent_key: Option<AgentKey>,
    pub target_kind: LineTargetKind,
    pub reason: LinePushReason,
    /// Message objects in the request (1..=5).
    pub message_objects: u8,
    /// Group member count when known (always `None` for users).
    pub group_members: Option<u32>,
    pub at: DateTime<Utc>,
}

/// Push usage of one agent (or of no agent: system notices) in a period.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinePushSummary {
    pub agent_key: Option<AgentKey>,
    /// Push requests.
    pub pushes: u64,
    /// Message objects over all requests.
    pub message_objects: u64,
    /// Estimated recipient-messages: message objects times the group's
    /// member count (1 for users; groups with an unknown count count 1).
    pub estimated_recipients: u64,
}

type ClaimRow = (String, String, String, DateTime<Utc>, String);
type IdentityRow = (String, String, String, DateTime<Utc>);
type SummaryRow = (Option<String>, i64, i64, i64);

fn claim_from_row(
    (group_id, group_name, claimed_by, claimed_at, skill_edits): ClaimRow,
) -> Result<LineGroupClaim> {
    Ok(LineGroupClaim {
        group_id,
        group_name,
        claimed_by,
        claimed_at,
        skill_edits: SkillEditMode::parse(&skill_edits).ok_or_else(|| {
            StoreError::Corrupt(format!("unknown line group skill_edits {skill_edits:?}"))
        })?,
    })
}

fn identity_from_row(row: IdentityRow) -> LineIdentity {
    let (line_user_id, person, display_name, bound_at) = row;
    LineIdentity {
        line_user_id,
        person_id: crate::PersonId::from_stored(person),
        display_name,
        bound_at,
    }
}

fn summary_from_row(row: SummaryRow) -> Result<LinePushSummary> {
    let (agent, pushes, objects, recipients) = row;
    let conv = |n: i64, what: &str| {
        u64::try_from(n).map_err(|_| StoreError::Corrupt(format!("line push {what}")))
    };
    Ok(LinePushSummary {
        agent_key: agent.as_deref().map(parse_agent_key).transpose()?,
        pushes: conv(pushes, "count")?,
        message_objects: conv(objects, "objects")?,
        estimated_recipients: conv(recipients, "recipients")?,
    })
}

/// SHA-256 of the normalized code.
fn hash_line_code(normalized: &str) -> Vec<u8> {
    Sha256::digest(normalized.as_bytes()).to_vec()
}

/// Random code of [`LINE_CODE_LEN`] symbols (rejection sampling, no bias).
fn random_line_code() -> String {
    let n = LINE_CODE_ALPHABET.len();
    let limit = (256 / n) * n;
    let mut out = String::with_capacity(LINE_CODE_LEN);
    while out.len() < LINE_CODE_LEN {
        let mut b = [0u8; 16];
        rand::fill(&mut b);
        for x in b {
            if out.len() < LINE_CODE_LEN && usize::from(x) < limit {
                out.push(char::from(LINE_CODE_ALPHABET[usize::from(x) % n]));
            }
        }
    }
    out
}

/// Rounds a timestamp up to whole seconds (exclusive range ends).
fn ceil_ts(t: DateTime<Utc>) -> DateTime<Utc> {
    let f = ts(t);
    if f < t { f + Duration::seconds(1) } else { f }
}

/// Whether `subject` is locked at `at`.
async fn locked_in(conn: &mut SqliteConnection, subject: &str, at: DateTime<Utc>) -> Result<bool> {
    let until: Option<Option<DateTime<Utc>>> =
        sqlx::query_scalar("SELECT locked_until FROM line_code_attempts WHERE subject = ?")
            .bind(subject)
            .fetch_optional(&mut *conn)
            .await?;
    Ok(until.flatten().is_some_and(|u| u > ts(at)))
}

/// Counts a failed attempt; the fifth consecutive failure locks the subject
/// out for [`LINE_CODE_LOCKOUT`] and resets the counter.
async fn record_failure(
    conn: &mut SqliteConnection,
    subject: &str,
    at: DateTime<Utc>,
) -> Result<()> {
    let failures: i64 = sqlx::query_scalar(
        "INSERT INTO line_code_attempts (subject, failures) VALUES (?, 1)
         ON CONFLICT (subject) DO UPDATE SET failures = failures + 1
         RETURNING failures",
    )
    .bind(subject)
    .fetch_one(&mut *conn)
    .await?;
    if failures >= LINE_CODE_MAX_FAILURES {
        sqlx::query(
            "UPDATE line_code_attempts SET failures = 0, locked_until = ? WHERE subject = ?",
        )
        .bind(ts(at + LINE_CODE_LOCKOUT))
        .bind(subject)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

async fn clear_failures(conn: &mut SqliteConnection, subject: &str) -> Result<()> {
    sqlx::query("DELETE FROM line_code_attempts WHERE subject = ?")
        .bind(subject)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// A valid code of `kind` (unexpired, tenant active): `(hash, tenant, creator)`.
async fn find_code(
    conn: &mut SqliteConnection,
    input: &str,
    kind: LineCodeKind,
    at: DateTime<Utc>,
) -> Result<Option<(Vec<u8>, String, String)>> {
    let Some(normalized) = normalize_line_code(input) else {
        return Ok(None);
    };
    let hash = hash_line_code(&normalized);
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT c.tenant_id, c.created_by FROM line_codes c
         JOIN tenants t ON t.id = c.tenant_id
         WHERE c.code_hash = ? AND c.kind = ? AND c.expires_at > ? AND t.status = 'active'",
    )
    .bind(&hash)
    .bind(kind.as_str())
    .bind(ts(at))
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.map(|(t, u)| (hash, t, u)))
}

impl TenantStore {
    /// Creates a one-time code of `kind` for `created_by` (a Discord user
    /// id), valid until `now + LINE_CODE_TTL`. Deletes this user's earlier
    /// unused codes of the same kind in this tenant. Role checks (admin for
    /// `group`, owner for `link`) are the caller's.
    pub async fn create_line_code(
        &self,
        kind: LineCodeKind,
        created_by: &str,
        now: DateTime<Utc>,
    ) -> Result<CreatedLineCode> {
        let expires_at = ts(now + LINE_CODE_TTL);
        let mut tx = crate::begin_write(&self.pool).await?;
        sqlx::query("DELETE FROM line_codes WHERE expires_at <= ?")
            .bind(ts(now))
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM line_codes WHERE tenant_id = ? AND kind = ? AND created_by = ?")
            .bind(&self.tid)
            .bind(kind.as_str())
            .bind(created_by)
            .execute(&mut *tx)
            .await?;
        for _ in 0..8 {
            let plain = random_line_code();
            let res = sqlx::query(
                "INSERT INTO line_codes (code_hash, kind, tenant_id, created_by, created_at, expires_at)
                 VALUES (?, ?, ?, ?, ?, ?)",
            )
            .bind(hash_line_code(&plain))
            .bind(kind.as_str())
            .bind(&self.tid)
            .bind(created_by)
            .bind(ts(now))
            .bind(expires_at)
            .execute(&mut *tx)
            .await;
            match res {
                Ok(_) => {
                    tx.commit().await?;
                    return Ok(CreatedLineCode {
                        code: format!("{}-{}", &plain[..4], &plain[4..]),
                        expires_at,
                    });
                }
                // Hash collision with another live code: draw again.
                Err(e) if is_unique_violation(&e) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Err(StoreError::Corrupt("line code generation".into()))
    }

    /// The tenant's custom group trigger keyword; `None` when it uses
    /// [`DEFAULT_LINE_KEYWORD`].
    pub async fn line_trigger_keyword(&self) -> Result<Option<String>> {
        let row: Option<(Option<String>,)> =
            sqlx::query_as("SELECT trigger_keyword FROM line_tenant_settings WHERE tenant_id = ?")
                .bind(&self.tid)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.and_then(|(k,)| k))
    }

    /// Sets (`Some`, validated with [`validate_line_keyword`] and stored
    /// trimmed) or clears (`None`: back to the default) the tenant's group
    /// trigger keyword. Role checks are the caller's. On an invalid keyword
    /// nothing is written.
    pub async fn set_line_trigger_keyword(
        &self,
        keyword: Option<&str>,
        updated_by: &str,
        now: DateTime<Utc>,
    ) -> Result<std::result::Result<(), KeywordError>> {
        let keyword = match keyword.map(validate_line_keyword).transpose() {
            Ok(k) => k,
            Err(e) => return Ok(Err(e)),
        };
        sqlx::query(
            "INSERT INTO line_tenant_settings (tenant_id, trigger_keyword, updated_by, updated_at)
             VALUES (?, ?, ?, ?)
             ON CONFLICT (tenant_id) DO UPDATE SET
                 trigger_keyword = excluded.trigger_keyword,
                 updated_by = excluded.updated_by,
                 updated_at = excluded.updated_at",
        )
        .bind(&self.tid)
        .bind(keyword)
        .bind(updated_by)
        .bind(ts(now))
        .execute(&self.pool)
        .await?;
        Ok(Ok(()))
    }

    /// The tenant's claimed groups, oldest first.
    pub async fn line_group_claims(&self) -> Result<Vec<LineGroupClaim>> {
        let rows: Vec<ClaimRow> = sqlx::query_as(
            "SELECT group_id, group_name, claimed_by, claimed_at, skill_edits FROM line_group_claims
             WHERE tenant_id = ? ORDER BY claimed_at, group_id",
        )
        .bind(&self.tid)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(claim_from_row).collect()
    }

    /// The tenant's claim on `group_id`, if it holds one.
    pub async fn line_group_claim(&self, group_id: &str) -> Result<Option<LineGroupClaim>> {
        let row: Option<ClaimRow> = sqlx::query_as(
            "SELECT group_id, group_name, claimed_by, claimed_at, skill_edits FROM line_group_claims
             WHERE tenant_id = ? AND group_id = ?",
        )
        .bind(&self.tid)
        .bind(group_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(claim_from_row).transpose()
    }

    /// The skill edit mode of a group the tenant holds; `None` when the
    /// tenant does not hold it (line-group-skill-edit-mode D1).
    pub async fn line_group_skill_edits(&self, group_id: &str) -> Result<Option<SkillEditMode>> {
        Ok(self
            .line_group_claim(group_id)
            .await?
            .map(|c| c.skill_edits))
    }

    /// Sets the skill edit mode of a group the tenant holds. Returns whether
    /// it held it.
    pub async fn set_line_group_skill_edits(
        &self,
        group_id: &str,
        mode: SkillEditMode,
    ) -> Result<bool> {
        let done = sqlx::query(
            "UPDATE line_group_claims SET skill_edits = ? WHERE tenant_id = ? AND group_id = ?",
        )
        .bind(mode.as_str())
        .bind(&self.tid)
        .bind(group_id)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Updates the stored name of a group the tenant holds. Returns whether
    /// it held it.
    pub async fn rename_line_group(&self, group_id: &str, group_name: &str) -> Result<bool> {
        let done = sqlx::query(
            "UPDATE line_group_claims SET group_name = ? WHERE tenant_id = ? AND group_id = ?",
        )
        .bind(group_name)
        .bind(&self.tid)
        .bind(group_id)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Releases the tenant's claim on a group. Returns whether it existed.
    /// Bindings are kept; the OA stays in the group (no departure is
    /// recorded: the claim trigger's departure row is removed in the same
    /// transaction), so the group is simply unclaimed and can be claimed again.
    pub async fn release_line_group(&self, group_id: &str) -> Result<bool> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let done =
            sqlx::query("DELETE FROM line_group_claims WHERE tenant_id = ? AND group_id = ?")
                .bind(&self.tid)
                .bind(group_id)
                .execute(&mut *tx)
                .await?;
        let existed = done.rows_affected() > 0;
        if existed {
            sqlx::query("DELETE FROM line_group_departures WHERE group_id = ?")
                .bind(group_id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(existed)
    }

    /// Records one push request of this tenant.
    pub async fn record_line_push(&self, push: &NewLinePush) -> Result<()> {
        sqlx::query(
            "INSERT INTO line_push_usage
                (tenant_id, agent_key, target_kind, reason, message_objects, group_members, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&self.tid)
        .bind(push.agent_key.map(|k| k.to_string()))
        .bind(push.target_kind.as_str())
        .bind(push.reason.as_str())
        .bind(i64::from(push.message_objects))
        .bind(push.group_members.map(i64::from))
        .bind(ts(push.at))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Push usage in `[from, to)`, one entry per agent (system pushes under
    /// `None`), ordered by agent key with `None` last.
    pub async fn line_push_summary(
        &self,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<LinePushSummary>> {
        let rows: Vec<SummaryRow> = sqlx::query_as(
            "SELECT agent_key, COUNT(*), SUM(message_objects),
                    SUM(message_objects * COALESCE(group_members, 1))
             FROM line_push_usage
             WHERE tenant_id = ? AND created_at >= ? AND created_at < ?
             GROUP BY agent_key ORDER BY agent_key IS NULL, agent_key",
        )
        .bind(&self.tid)
        .bind(ts(from))
        .bind(ceil_ts(to))
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(summary_from_row).collect()
    }
}

impl OperatorStore {
    /// Redeems a `group` code posted in `group_id` (named `group_name`),
    /// in one transaction: lockout check for subject `group:<group_id>`,
    /// code lookup (kind, expiry, tenant `active`), then the claim checks of
    /// shared-discord-bot's `claim_guild` (already held, held by other,
    /// `max_per_tenant`, `max_total`). Failures (`Invalid`) count toward the
    /// lockout; a success clears it. `input` is raw user text
    /// ([`normalize_line_code`] applies).
    pub async fn redeem_group_code(
        &self,
        input: &str,
        group_id: &str,
        group_name: &str,
        max_total: u32,
        max_per_tenant: u32,
        now: DateTime<Utc>,
    ) -> Result<GroupRedeem> {
        let subject = format!("group:{group_id}");
        let mut tx = crate::begin_write(&self.pool).await?;
        if locked_in(&mut tx, &subject, now).await? {
            return Ok(GroupRedeem::Locked);
        }
        let Some((hash, tid, created_by)) =
            find_code(&mut tx, input, LineCodeKind::Group, now).await?
        else {
            record_failure(&mut tx, &subject, now).await?;
            tx.commit().await?;
            return Ok(GroupRedeem::Invalid);
        };
        let tenant = parse_tenant_id(&tid)?;
        let holder: Option<String> =
            sqlx::query_scalar("SELECT tenant_id FROM line_group_claims WHERE group_id = ?")
                .bind(group_id)
                .fetch_optional(&mut *tx)
                .await?;
        let already = match holder {
            Some(t) if t == tid => true,
            Some(_) => return Ok(GroupRedeem::TakenByOther),
            None => false,
        };
        if !already {
            let mine: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM line_group_claims WHERE tenant_id = ?")
                    .bind(&tid)
                    .fetch_one(&mut *tx)
                    .await?;
            if mine >= i64::from(max_per_tenant) {
                return Ok(GroupRedeem::TenantLimit { tenant });
            }
            let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM line_group_claims")
                .fetch_one(&mut *tx)
                .await?;
            if total >= i64::from(max_total) {
                return Ok(GroupRedeem::Capacity);
            }
            let res = sqlx::query(
                "INSERT INTO line_group_claims (group_id, tenant_id, group_name, claimed_by, claimed_at)
                 VALUES (?, ?, ?, ?, ?)",
            )
            .bind(group_id)
            .bind(&tid)
            .bind(group_name)
            .bind(&created_by)
            .bind(crate::now())
            .execute(&mut *tx)
            .await;
            match res {
                Ok(_) => {}
                Err(e) if is_unique_violation(&e) => return Ok(GroupRedeem::TakenByOther),
                Err(e) => return Err(e.into()),
            }
        }
        sqlx::query("DELETE FROM line_codes WHERE code_hash = ?")
            .bind(&hash)
            .execute(&mut *tx)
            .await?;
        clear_failures(&mut tx, &subject).await?;
        tx.commit().await?;
        Ok(if already {
            GroupRedeem::AlreadyOwned { tenant }
        } else {
            GroupRedeem::Claimed { tenant }
        })
    }

    /// The tenant holding `group_id` (any tenant status) and its claim.
    pub async fn line_group_owner(
        &self,
        group_id: &str,
    ) -> Result<Option<(TenantId, LineGroupClaim)>> {
        let row: Option<(String, String, String, String, DateTime<Utc>, String)> = sqlx::query_as(
            "SELECT tenant_id, group_id, group_name, claimed_by, claimed_at, skill_edits
             FROM line_group_claims WHERE group_id = ?",
        )
        .bind(group_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(|(t, g, n, b, a, m)| Ok((parse_tenant_id(&t)?, claim_from_row((g, n, b, a, m))?)))
            .transpose()
    }

    /// The person `line_user_id` is bound to, if any.
    pub async fn line_identity(&self, line_user_id: &str) -> Result<Option<LineIdentity>> {
        let row: Option<IdentityRow> = sqlx::query_as(
            "SELECT ext_id, person_id, display_name, bound_at
             FROM identities WHERE kind = 'line' AND ext_id = ?",
        )
        .bind(line_user_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(identity_from_row))
    }

    /// Removes the claim on `group_id` whoever holds it (the OA was removed
    /// from the group). Returns the tenant that held it.
    pub async fn remove_line_claim_by_group(&self, group_id: &str) -> Result<Option<TenantId>> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let t: Option<String> = sqlx::query_scalar(
            "DELETE FROM line_group_claims WHERE group_id = ? RETURNING tenant_id",
        )
        .bind(group_id)
        .fetch_optional(&mut *tx)
        .await?;
        // The OA is already out of the group: drop the departure the trigger
        // recorded.
        sqlx::query("DELETE FROM line_group_departures WHERE group_id = ?")
            .bind(group_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        t.as_deref().map(parse_tenant_id).transpose()
    }

    /// Number of claimed groups on the platform.
    pub async fn line_group_count(&self) -> Result<u32> {
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM line_group_claims")
            .fetch_one(&self.pool)
            .await?;
        u32::try_from(n).map_err(|_| StoreError::Corrupt("line group count".into()))
    }

    /// Groups recorded as departures and not claimed again (to leave).
    pub async fn pending_line_departures(&self) -> Result<Vec<String>> {
        let mut tx = crate::begin_write(&self.pool).await?;
        sqlx::query(
            "DELETE FROM line_group_departures
             WHERE group_id IN (SELECT group_id FROM line_group_claims)",
        )
        .execute(&mut *tx)
        .await?;
        let groups: Vec<String> =
            sqlx::query_scalar("SELECT group_id FROM line_group_departures ORDER BY group_id")
                .fetch_all(&mut *tx)
                .await?;
        tx.commit().await?;
        Ok(groups)
    }

    /// Deletes departure rows (after leaving, or for groups claimed again).
    pub async fn clear_line_departures(&self, group_ids: &[String]) -> Result<()> {
        let mut tx = crate::begin_write(&self.pool).await?;
        for g in group_ids {
            sqlx::query("DELETE FROM line_group_departures WHERE group_id = ?")
                .bind(g)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Whether `subject` (`group:<id>` / `user:<id>`) is locked at `now`.
    pub async fn line_code_locked(&self, subject: &str, now: DateTime<Utc>) -> Result<bool> {
        let mut conn = self.pool.acquire().await?;
        locked_in(&mut conn, subject, now).await
    }

    /// Push usage of every tenant in `[from, to)` (operator CLI), grouped by
    /// tenant then agent.
    pub async fn line_push_usage_by_tenant(
        &self,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<(TenantId, LinePushSummary)>> {
        let rows: Vec<(String, Option<String>, i64, i64, i64)> = sqlx::query_as(
            "SELECT tenant_id, agent_key, COUNT(*), SUM(message_objects),
                    SUM(message_objects * COALESCE(group_members, 1))
             FROM line_push_usage
             WHERE created_at >= ? AND created_at < ?
             GROUP BY tenant_id, agent_key
             ORDER BY tenant_id, agent_key IS NULL, agent_key",
        )
        .bind(ts(from))
        .bind(ceil_ts(to))
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|(t, a, p, m, r)| Ok((parse_tenant_id(&t)?, summary_from_row((a, p, m, r))?)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;

    const MAX: u32 = 100;
    const PER: u32 = 20;

    fn t0() -> DateTime<Utc> {
        "2026-11-08T10:00:00Z".parse().unwrap()
    }

    async fn tenant(store: &Store, name: &str, owner: &str) -> TenantId {
        store
            .operator()
            .create_tenant(name, owner)
            .await
            .unwrap()
            .id
    }

    async fn group_code(store: &Store, t: TenantId, by: &str, at: DateTime<Utc>) -> String {
        store
            .tenant(t)
            .create_line_code(LineCodeKind::Group, by, at)
            .await
            .unwrap()
            .code
    }

    #[tokio::test]
    async fn code_format_and_normalization() {
        let store = Store::open_in_memory().await.unwrap();
        let t = tenant(&store, "a", "o1").await;
        let c = store
            .tenant(t)
            .create_line_code(LineCodeKind::Group, "o1", t0())
            .await
            .unwrap();
        assert_eq!(c.code.len(), 9);
        assert_eq!(c.code.as_bytes()[4], b'-');
        assert!(normalize_line_code(&c.code).is_some());
        assert_eq!(c.expires_at, t0() + LINE_CODE_TTL);
        // Lowercase and spaces are accepted when redeeming.
        let sloppy = c.code.to_lowercase().replace('-', " ");
        let op = store.operator();
        assert_eq!(
            op.redeem_group_code(&sloppy, "G1", "n", MAX, PER, t0())
                .await
                .unwrap(),
            GroupRedeem::Claimed { tenant: t }
        );
    }

    #[tokio::test]
    async fn two_tenants_race_for_one_group() {
        let store = Store::open_in_memory().await.unwrap();
        let a = tenant(&store, "a", "oa").await;
        let b = tenant(&store, "b", "ob").await;
        let ca = group_code(&store, a, "oa", t0()).await;
        let cb = group_code(&store, b, "ob", t0()).await;
        let op = store.operator();
        let (ra, rb) = tokio::join!(
            op.redeem_group_code(&ca, "G1", "n", MAX, PER, t0()),
            op.redeem_group_code(&cb, "G1", "n", MAX, PER, t0()),
        );
        let (ra, rb) = (ra.unwrap(), rb.unwrap());
        let claimed = [ra, rb]
            .iter()
            .filter(|r| matches!(r, GroupRedeem::Claimed { .. }))
            .count();
        let taken = [ra, rb]
            .iter()
            .filter(|r| **r == GroupRedeem::TakenByOther)
            .count();
        assert_eq!((claimed, taken), (1, 1), "{ra:?} {rb:?}");
        assert_eq!(op.line_group_count().await.unwrap(), 1);
        let (holder, claim) = op.line_group_owner("G1").await.unwrap().unwrap();
        assert!(holder == a || holder == b);
        assert_eq!(claim.group_id, "G1");
    }

    #[tokio::test]
    async fn taken_by_other_keeps_code_and_does_not_count_failure() {
        let store = Store::open_in_memory().await.unwrap();
        let a = tenant(&store, "a", "oa").await;
        let b = tenant(&store, "b", "ob").await;
        let op = store.operator();
        let ca = group_code(&store, a, "oa", t0()).await;
        let cb = group_code(&store, b, "ob", t0()).await;
        op.redeem_group_code(&ca, "G1", "n", MAX, PER, t0())
            .await
            .unwrap();
        for _ in 0..7 {
            assert_eq!(
                op.redeem_group_code(&cb, "G1", "n", MAX, PER, t0())
                    .await
                    .unwrap(),
                GroupRedeem::TakenByOther
            );
        }
        assert!(!op.line_code_locked("group:G1", t0()).await.unwrap());
        // The code still works for another group.
        assert_eq!(
            op.redeem_group_code(&cb, "G2", "n", MAX, PER, t0())
                .await
                .unwrap(),
            GroupRedeem::Claimed { tenant: b }
        );
    }

    #[tokio::test]
    async fn tenant_limit_and_capacity_keep_the_code() {
        let store = Store::open_in_memory().await.unwrap();
        let a = tenant(&store, "a", "oa").await;
        let b = tenant(&store, "b", "ob").await;
        let op = store.operator();
        let c = group_code(&store, a, "oa", t0()).await;
        assert_eq!(
            op.redeem_group_code(&c, "G1", "n", MAX, 1, t0())
                .await
                .unwrap(),
            GroupRedeem::Claimed { tenant: a }
        );
        let c = group_code(&store, a, "oa", t0()).await;
        assert_eq!(
            op.redeem_group_code(&c, "G2", "n", MAX, 1, t0())
                .await
                .unwrap(),
            GroupRedeem::TenantLimit { tenant: a }
        );
        // Raising the limit makes the same code work.
        assert_eq!(
            op.redeem_group_code(&c, "G2", "n", MAX, 2, t0())
                .await
                .unwrap(),
            GroupRedeem::Claimed { tenant: a }
        );
        let cb = group_code(&store, b, "ob", t0()).await;
        assert_eq!(
            op.redeem_group_code(&cb, "G3", "n", 2, PER, t0())
                .await
                .unwrap(),
            GroupRedeem::Capacity
        );
        assert_eq!(
            op.redeem_group_code(&cb, "G3", "n", 3, PER, t0())
                .await
                .unwrap(),
            GroupRedeem::Claimed { tenant: b }
        );
        assert!(!op.line_code_locked("group:G3", t0()).await.unwrap());
    }

    #[tokio::test]
    async fn already_owned_consumes_the_code() {
        let store = Store::open_in_memory().await.unwrap();
        let a = tenant(&store, "a", "oa").await;
        let op = store.operator();
        let c = group_code(&store, a, "oa", t0()).await;
        op.redeem_group_code(&c, "G1", "n", MAX, PER, t0())
            .await
            .unwrap();
        let c = group_code(&store, a, "oa", t0()).await;
        assert_eq!(
            op.redeem_group_code(&c, "G1", "n", MAX, PER, t0())
                .await
                .unwrap(),
            GroupRedeem::AlreadyOwned { tenant: a }
        );
        assert_eq!(
            op.redeem_group_code(&c, "G1", "n", MAX, PER, t0())
                .await
                .unwrap(),
            GroupRedeem::Invalid
        );
    }

    #[tokio::test]
    async fn claims_rename_release_and_departures() {
        let store = Store::open_in_memory().await.unwrap();
        let a = tenant(&store, "a", "oa").await;
        let b = tenant(&store, "b", "ob").await;
        let op = store.operator();
        let ts_a = store.tenant(a);
        for g in ["G1", "G2"] {
            let c = group_code(&store, a, "oa", t0()).await;
            op.redeem_group_code(&c, g, "name", MAX, PER, t0())
                .await
                .unwrap();
        }
        assert_eq!(ts_a.line_group_claims().await.unwrap().len(), 2);
        assert_eq!(
            ts_a.line_group_claim("G1")
                .await
                .unwrap()
                .unwrap()
                .claimed_by,
            "oa"
        );
        assert!(
            store
                .tenant(b)
                .line_group_claim("G1")
                .await
                .unwrap()
                .is_none()
        );
        assert!(ts_a.rename_line_group("G1", "new").await.unwrap());
        assert!(!store.tenant(b).rename_line_group("G1", "x").await.unwrap());
        assert_eq!(
            ts_a.line_group_claim("G1")
                .await
                .unwrap()
                .unwrap()
                .group_name,
            "new"
        );
        // Release records no departure; another tenant cannot release it.
        assert!(!store.tenant(b).release_line_group("G1").await.unwrap());
        assert!(op.pending_line_departures().await.unwrap().is_empty());
        assert!(ts_a.release_line_group("G1").await.unwrap());
        assert!(!ts_a.release_line_group("G1").await.unwrap());
        assert!(op.pending_line_departures().await.unwrap().is_empty());
        // Claimed again by another tenant.
        let c = group_code(&store, b, "ob", t0()).await;
        op.redeem_group_code(&c, "G1", "n", MAX, PER, t0())
            .await
            .unwrap();
        assert!(op.pending_line_departures().await.unwrap().is_empty());
        // The OA being kicked leaves no departure.
        assert_eq!(op.remove_line_claim_by_group("G1").await.unwrap(), Some(b));
        assert_eq!(op.remove_line_claim_by_group("G2").await.unwrap(), Some(a));
        assert_eq!(op.remove_line_claim_by_group("G2").await.unwrap(), None);
        assert!(op.pending_line_departures().await.unwrap().is_empty());
        // clear_line_departures
        let c = group_code(&store, a, "oa", t0()).await;
        op.redeem_group_code(&c, "G9", "n", MAX, PER, t0())
            .await
            .unwrap();
        ts_a.release_line_group("G9").await.unwrap();
        assert!(op.pending_line_departures().await.unwrap().is_empty());
        sqlx::query("INSERT INTO line_group_departures (group_id, released_at) VALUES ('G9', '0')")
            .execute(store.pool())
            .await
            .unwrap();
        op.clear_line_departures(&["G9".to_string()]).await.unwrap();
        assert!(op.pending_line_departures().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn code_expiry_reuse_and_replacement() {
        let store = Store::open_in_memory().await.unwrap();
        let a = tenant(&store, "a", "oa").await;
        let op = store.operator();
        let c = group_code(&store, a, "oa", t0()).await;
        let late = t0() + LINE_CODE_TTL;
        assert_eq!(
            op.redeem_group_code(&c, "G1", "n", MAX, PER, late)
                .await
                .unwrap(),
            GroupRedeem::Invalid
        );
        let c = group_code(&store, a, "oa", t0()).await;
        let c2 = group_code(&store, a, "oa", t0()).await;
        // A new code replaces the user's earlier unused one.
        assert_eq!(
            op.redeem_group_code(&c, "G1", "n", MAX, PER, t0())
                .await
                .unwrap(),
            GroupRedeem::Invalid
        );
        assert_eq!(
            op.redeem_group_code(&c2, "G1", "n", MAX, PER, t0() + Duration::minutes(9))
                .await
                .unwrap(),
            GroupRedeem::Claimed { tenant: a }
        );
        // Used code.
        assert_eq!(
            op.redeem_group_code(&c2, "G2", "n", MAX, PER, t0())
                .await
                .unwrap(),
            GroupRedeem::Invalid
        );
        // Garbage input.
        assert_eq!(
            op.redeem_group_code("hello", "G3", "n", MAX, PER, t0())
                .await
                .unwrap(),
            GroupRedeem::Invalid
        );
    }

    #[tokio::test]
    async fn lockout_after_five_failures() {
        let store = Store::open_in_memory().await.unwrap();
        let a = tenant(&store, "a", "oa").await;
        let op = store.operator();
        for i in 0..5 {
            assert_eq!(
                op.redeem_group_code("AAAA-AAAA", "G1", "n", MAX, PER, t0())
                    .await
                    .unwrap(),
                GroupRedeem::Invalid,
                "attempt {i}"
            );
        }
        assert!(op.line_code_locked("group:G1", t0()).await.unwrap());
        assert!(!op.line_code_locked("group:G2", t0()).await.unwrap());
        let c = group_code(&store, a, "oa", t0()).await;
        assert_eq!(
            op.redeem_group_code(&c, "G1", "n", MAX, PER, t0())
                .await
                .unwrap(),
            GroupRedeem::Locked
        );
        // Still locked just before the end, free at the end.
        let end = t0() + LINE_CODE_LOCKOUT;
        assert!(
            op.line_code_locked("group:G1", end - Duration::seconds(1))
                .await
                .unwrap()
        );
        assert!(!op.line_code_locked("group:G1", end).await.unwrap());
        let c = group_code(&store, a, "oa", end).await;
        assert_eq!(
            op.redeem_group_code(&c, "G1", "n", MAX, PER, end)
                .await
                .unwrap(),
            GroupRedeem::Claimed { tenant: a }
        );
    }

    #[tokio::test]
    async fn success_clears_failures() {
        let store = Store::open_in_memory().await.unwrap();
        let a = tenant(&store, "a", "oa").await;
        let op = store.operator();
        for _ in 0..4 {
            op.redeem_group_code("AAAA-AAAA", "G1", "n", MAX, PER, t0())
                .await
                .unwrap();
        }
        let c = group_code(&store, a, "oa", t0()).await;
        assert!(matches!(
            op.redeem_group_code(&c, "G1", "n", MAX, PER, t0())
                .await
                .unwrap(),
            GroupRedeem::Claimed { .. }
        ));
        for _ in 0..4 {
            op.redeem_group_code("AAAA-AAAA", "G1", "n", MAX, PER, t0())
                .await
                .unwrap();
        }
        assert!(!op.line_code_locked("group:G1", t0()).await.unwrap());
    }

    #[tokio::test]
    async fn suspended_tenant_code_is_invalid() {
        let store = Store::open_in_memory().await.unwrap();
        let a = tenant(&store, "a", "oa").await;
        let op = store.operator();
        let g = group_code(&store, a, "oa", t0()).await;
        assert!(op.suspend(a).await.unwrap());
        assert_eq!(
            op.redeem_group_code(&g, "G1", "n", MAX, PER, t0())
                .await
                .unwrap(),
            GroupRedeem::Invalid
        );
    }

    #[tokio::test]
    async fn push_summary_numbers_and_order() {
        let store = Store::open_in_memory().await.unwrap();
        let a = tenant(&store, "a", "oa").await;
        let b = tenant(&store, "b", "ob").await;
        let k1 = AgentKey::random();
        let k2 = AgentKey::random();
        let (k1, k2) = if k1.to_string() < k2.to_string() {
            (k1, k2)
        } else {
            (k2, k1)
        };
        let ta = store.tenant(a);
        let push = |agent: Option<AgentKey>, kind, objs, members, at| NewLinePush {
            agent_key: agent,
            target_kind: kind,
            reason: LinePushReason::Schedule,
            message_objects: objs,
            group_members: members,
            at,
        };
        let g = LineTargetKind::Group;
        let u = LineTargetKind::User;
        for p in [
            push(Some(k2), g, 2, Some(10), t0()),
            push(Some(k2), g, 1, None, t0()),
            push(Some(k2), u, 3, None, t0() + Duration::hours(1)),
            push(Some(k1), g, 1, Some(5), t0()),
            push(None, u, 1, None, t0()),
            // Outside the period.
            push(Some(k1), g, 5, Some(100), t0() + Duration::days(40)),
        ] {
            ta.record_line_push(&p).await.unwrap();
        }
        store
            .tenant(b)
            .record_line_push(&push(Some(k1), g, 1, Some(7), t0()))
            .await
            .unwrap();
        let from = t0() - Duration::days(1);
        let to = t0() + Duration::days(30);
        let s = ta.line_push_summary(from, to).await.unwrap();
        let sum = |k, p, m, r| LinePushSummary {
            agent_key: k,
            pushes: p,
            message_objects: m,
            estimated_recipients: r,
        };
        assert_eq!(
            s,
            vec![
                sum(Some(k1), 1, 1, 5),
                sum(Some(k2), 3, 6, 2 * 10 + 1 + 3),
                sum(None, 1, 1, 1),
            ]
        );
        let all = store
            .operator()
            .line_push_usage_by_tenant(from, to)
            .await
            .unwrap();
        assert_eq!(all.len(), 4);
        assert_eq!(all.iter().filter(|(t, _)| *t == b).count(), 1);
        assert_eq!(
            all.iter().find(|(t, _)| *t == b).unwrap().1,
            sum(Some(k1), 1, 1, 7)
        );
    }

    #[tokio::test]
    async fn tenant_deletion_removes_line_data_but_keeps_push_usage() {
        let store = Store::open_in_memory().await.unwrap();
        let a = tenant(&store, "a", "oa").await;
        let op = store.operator();
        let ta = store.tenant(a);
        let c = group_code(&store, a, "oa", t0()).await;
        op.redeem_group_code(&c, "G1", "n", MAX, PER, t0())
            .await
            .unwrap();
        let _pending = group_code(&store, a, "oa", t0()).await;
        ta.record_line_push(&NewLinePush {
            agent_key: None,
            target_kind: LineTargetKind::User,
            reason: LinePushReason::System,
            message_objects: 1,
            group_members: None,
            at: t0(),
        })
        .await
        .unwrap();
        ta.delete_tenant().await.unwrap();
        for (table, expected) in [
            ("SELECT COUNT(*) FROM line_group_claims", 0),
            ("SELECT COUNT(*) FROM line_codes", 0),
            ("SELECT COUNT(*) FROM line_push_usage", 1),
        ] {
            let n: i64 = sqlx::query_scalar(table)
                .fetch_one(store.pool())
                .await
                .unwrap();
            assert_eq!(n, expected, "{table}");
        }
        // The cascade recorded the departure.
        assert_eq!(op.pending_line_departures().await.unwrap(), vec!["G1"]);
        assert_eq!(op.line_group_count().await.unwrap(), 0);
    }

    #[test]
    fn keyword_validation() {
        assert_eq!(validate_line_keyword("  oma "), Ok("oma".into()));
        assert_eq!(validate_line_keyword("小花"), Ok("小花".into()));
        assert_eq!(validate_line_keyword(&"a".repeat(16)), Ok("a".repeat(16)));
        // 16 emoji are 16 chars (but more bytes / UTF-16 units).
        assert_eq!(validate_line_keyword(&"🌸".repeat(16)), Ok("🌸".repeat(16)));
        assert_eq!(
            validate_line_keyword(&"a".repeat(17)),
            Err(KeywordError::TooLong)
        );
        assert_eq!(validate_line_keyword(""), Err(KeywordError::Empty));
        assert_eq!(
            validate_line_keyword(" \u{3000} "),
            Err(KeywordError::Empty)
        );
        assert_eq!(
            validate_line_keyword("hey bot"),
            Err(KeywordError::Whitespace)
        );
        assert_eq!(
            validate_line_keyword("hey\u{3000}bot"),
            Err(KeywordError::Whitespace)
        );
        assert_eq!(
            validate_line_keyword("a\u{7}b"),
            Err(KeywordError::Whitespace)
        );
        assert_eq!(
            validate_line_keyword("@bot"),
            Err(KeywordError::ReservedPrefix)
        );
        assert_eq!(
            validate_line_keyword("/bot"),
            Err(KeywordError::ReservedPrefix)
        );
    }

    #[tokio::test]
    async fn trigger_keyword_set_clear_and_isolation() {
        let store = Store::open_in_memory().await.unwrap();
        let a = tenant(&store, "a", "oa").await;
        let b = tenant(&store, "b", "ob").await;
        let ta = store.tenant(a);
        assert_eq!(ta.line_trigger_keyword().await.unwrap(), None);
        ta.set_line_trigger_keyword(Some(" 小花 "), "oa", t0())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ta.line_trigger_keyword().await.unwrap().as_deref(),
            Some("小花")
        );
        ta.set_line_trigger_keyword(Some("Bot"), "oa", t0())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ta.line_trigger_keyword().await.unwrap().as_deref(),
            Some("Bot")
        );
        // Invalid: rejected, nothing written.
        assert_eq!(
            ta.set_line_trigger_keyword(Some("hey bot"), "oa", t0())
                .await
                .unwrap(),
            Err(KeywordError::Whitespace)
        );
        assert_eq!(
            ta.line_trigger_keyword().await.unwrap().as_deref(),
            Some("Bot")
        );
        // Other tenants are unaffected.
        assert_eq!(store.tenant(b).line_trigger_keyword().await.unwrap(), None);
        ta.set_line_trigger_keyword(None, "oa", t0())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ta.line_trigger_keyword().await.unwrap(), None);
    }

    #[tokio::test]
    async fn trigger_keyword_is_deleted_with_the_tenant() {
        let store = Store::open_in_memory().await.unwrap();
        let a = tenant(&store, "a", "oa").await;
        store
            .tenant(a)
            .set_line_trigger_keyword(Some("小花"), "oa", t0())
            .await
            .unwrap()
            .unwrap();
        store.tenant(a).delete_tenant().await.unwrap();
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM line_tenant_settings")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(n, 0);
    }
}
