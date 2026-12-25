//! [`MfaStore`]: console two-factor authentication of persons
//! (console-totp-2fa, console-two-factor spec).
//!
//! A person may turn on a TOTP second factor ([`totp`]) with ten single-use
//! recovery codes. Signing in to the console then takes the OAuth identity
//! plus a code: the console holds the person in an [`MfaChallenge`] (its own
//! table and cookie, D2) until the code is entered.
//!
//! # Tables (D1, D2)
//!
//! | table                  | key                         | holds |
//! |------------------------|-----------------------------|-------|
//! | `person_totp`          | `person_id`                 | encrypted secret; `enabled_at` NULL while being set up; last accepted step |
//! | `person_recovery_codes`| `(person_id, code_hash)`    | SHA-256 of each code, `used_at` |
//! | `person_mfa_failures`  | `person_id`                 | consecutive failures, lockout |
//! | `mfa_challenges`       | `id_hash` (SHA-256 of the cookie) | the person between OAuth and the code |
//!
//! # Secrets
//!
//! The TOTP secret is stored only as [`MasterKey`] ciphertext whose
//! associated data names the person ([`secret_aad`]), so it cannot be moved
//! to another account. Recovery codes are stored only as salted SHA-256
//! hashes: they are 50-bit random values, so a slow hash adds nothing.
//! Nothing here is ever logged.
//!
//! # Verification
//!
//! Every check of a code ([`MfaStore::verify_login`], [`MfaStore::disable`],
//! [`MfaStore::regenerate_recovery_codes`]) runs in one write transaction
//! that checks the lockout, verifies the code, records the accepted TOTP
//! step (so a code is accepted once, even by two concurrent requests) or
//! consumes the recovery code, and counts the failure or clears the count.

pub mod totp;

use chrono::{DateTime, Duration, Utc};
use sha2::{Digest, Sha256};
use sqlx::sqlite::SqlitePool;
use sqlx::{Sqlite, Transaction};

use crate::crypto::{MasterKey, SecretString};
use crate::{IdentityKind, PersonId, Result, StoreError, begin_write, ts};

/// Consecutive failed verifications that lock a person's 2FA (D5).
pub const MFA_MAX_FAILURES: i64 = 5;
/// How long a lockout lasts.
pub const MFA_LOCKOUT: Duration = Duration::minutes(15);
/// How long an unconfirmed setup stays usable.
pub const MFA_SETUP_TTL: Duration = Duration::minutes(15);
/// Lifetime of a sign-in challenge (never extended).
pub const MFA_CHALLENGE_TTL: Duration = Duration::minutes(5);
/// Recovery codes generated at a time.
pub const RECOVERY_CODE_COUNT: usize = 10;
/// Characters of a recovery code, without the separator.
const RECOVERY_CODE_LEN: usize = 10;
const RECOVERY_ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz234567";

/// Associated data of a person's encrypted TOTP secret.
pub(crate) fn secret_aad(person_id: &str) -> Vec<u8> {
    format!("totp:{person_id}").into_bytes()
}

// ----- codes -------------------------------------------------------------------

/// What a person typed into a code field, classified by shape.
#[derive(Clone, PartialEq, Eq)]
pub enum CodeInput {
    /// Six digits (spaces removed).
    Totp(String),
    /// Ten recovery-code characters (lowercase; spaces and hyphens removed).
    Recovery(String),
    /// Neither.
    Invalid,
}

impl std::fmt::Debug for CodeInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Totp(_) => "Totp(<redacted>)",
            Self::Recovery(_) => "Recovery(<redacted>)",
            Self::Invalid => "Invalid",
        })
    }
}

impl CodeInput {
    /// Classifies `raw`: whitespace and hyphens are ignored, letters are
    /// case-insensitive.
    pub fn parse(raw: &str) -> Self {
        let cleaned: String = raw
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '-')
            .map(|c| c.to_ascii_lowercase())
            .collect();
        if cleaned.len() == totp::DIGITS as usize && cleaned.bytes().all(|b| b.is_ascii_digit()) {
            return Self::Totp(cleaned);
        }
        if cleaned.len() == RECOVERY_CODE_LEN
            && cleaned.bytes().all(|b| RECOVERY_ALPHABET.contains(&b))
        {
            return Self::Recovery(cleaned);
        }
        Self::Invalid
    }
}

/// `RECOVERY_CODE_COUNT` fresh recovery codes, formatted `xxxxx-xxxxx`.
fn generate_recovery_codes() -> Vec<String> {
    (0..RECOVERY_CODE_COUNT)
        .map(|_| {
            let mut bytes = [0u8; RECOVERY_CODE_LEN];
            rand::fill(&mut bytes);
            // 256 is a multiple of 32, so `% 32` keeps the choice uniform.
            let chars: String = bytes
                .iter()
                .map(|b| RECOVERY_ALPHABET[usize::from(*b) % RECOVERY_ALPHABET.len()] as char)
                .collect();
            format!("{}-{}", &chars[..5], &chars[5..])
        })
        .collect()
}

/// Stored hash of a normalized recovery code of `person_id`.
fn recovery_hash(person_id: &str, normalized: &str) -> Vec<u8> {
    let mut h = Sha256::new();
    h.update(b"agents-recovery-code\0");
    h.update(person_id.as_bytes());
    h.update(b"\0");
    h.update(normalized.as_bytes());
    h.finalize().to_vec()
}

// ----- results -----------------------------------------------------------------

/// A person's 2FA state (no secrets).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MfaStatus {
    /// Not turned on (and no setup in progress).
    Off,
    /// A setup was started and not confirmed yet; it lapses after
    /// [`MFA_SETUP_TTL`].
    Pending { since: DateTime<Utc> },
    /// Turned on.
    On {
        enabled_at: DateTime<Utc>,
        recovery_codes_left: u32,
    },
}

impl MfaStatus {
    pub fn is_on(&self) -> bool {
        matches!(self, Self::On { .. })
    }
}

/// How a code check passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    Totp,
    /// A recovery code was used up; `remaining` are left.
    RecoveryCode {
        remaining: u32,
    },
}

/// Outcome of an action guarded by a code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Guarded<T> {
    /// The code was right and the action was carried out.
    Done(T),
    /// The code was wrong (or of a kind the action does not accept). With
    /// `locked_until`, this failure started a lockout.
    Failed { locked_until: Option<DateTime<Utc>> },
    /// Locked out; the code was not checked.
    Locked(DateTime<Utc>),
    /// The person has no 2FA turned on.
    NotEnabled,
}

/// Outcome of [`MfaStore::confirm_setup`].
#[derive(Clone, PartialEq, Eq)]
pub enum ConfirmSetup {
    /// 2FA is on; these recovery codes are shown once and never again.
    Enabled { recovery_codes: Vec<String> },
    /// The code does not match the secret being set up.
    WrongCode,
    /// No setup in progress (never started, lapsed, or already confirmed).
    NoSetup,
}

impl std::fmt::Debug for ConfirmSetup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Enabled { .. } => "Enabled { recovery_codes: <redacted> }",
            Self::WrongCode => "WrongCode",
            Self::NoSetup => "NoSetup",
        })
    }
}

/// Why 2FA cannot be turned off (D6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisableBlocker {
    /// The person is a platform operator, who must keep 2FA
    /// (console-operator-tools D4).
    Operator,
}

/// A pending sign-in between OAuth and the second step.
#[derive(Clone, PartialEq, Eq)]
pub struct MfaChallenge {
    pub person_id: PersonId,
    /// CSRF token of the second-step form. Never logged.
    pub csrf_token: String,
    /// The identity kind the person signed in with (for events).
    pub login_kind: IdentityKind,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

impl std::fmt::Debug for MfaChallenge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MfaChallenge")
            .field("person_id", &self.person_id)
            .field("csrf_token", &"<redacted>")
            .field("login_kind", &self.login_kind)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

/// What [`MfaStore::reset`] removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResetReport {
    /// The person had 2FA turned on or a setup in progress.
    pub had_mfa: bool,
    /// Console sessions and challenges deleted.
    pub sessions: u64,
    /// The person was a platform operator; the role was revoked with the
    /// reset (console-operator-tools D4).
    pub was_operator: bool,
}

// ----- store -------------------------------------------------------------------

/// Two-factor state of persons. Obtained from [`crate::Store::mfa`].
#[derive(Debug, Clone)]
pub struct MfaStore {
    pool: SqlitePool,
}

/// The `person_totp` row.
struct TotpRow {
    encrypted_secret: Vec<u8>,
    enabled_at: Option<DateTime<Utc>>,
    pending_since: DateTime<Utc>,
    last_used_step: Option<i64>,
}

async fn totp_row(tx: &mut Transaction<'static, Sqlite>, person: &str) -> Result<Option<TotpRow>> {
    type Row = (Vec<u8>, Option<DateTime<Utc>>, DateTime<Utc>, Option<i64>);
    let row: Option<Row> = sqlx::query_as(
        "SELECT encrypted_secret, enabled_at, pending_since, last_used_step
             FROM person_totp WHERE person_id = ?",
    )
    .bind(person)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.map(
        |(encrypted_secret, enabled_at, pending_since, last_used_step)| TotpRow {
            encrypted_secret,
            enabled_at,
            pending_since,
            last_used_step,
        },
    ))
}

fn decrypt_secret(master: &MasterKey, person: &str, blob: &[u8]) -> Result<SecretString> {
    let plain = master.decrypt(blob, &secret_aad(person))?;
    let text = String::from_utf8(plain)
        .map_err(|_| StoreError::Corrupt("TOTP secret is not UTF-8".into()))?;
    Ok(SecretString::new(text))
}

async fn recovery_codes_left(tx: &mut Transaction<'static, Sqlite>, person: &str) -> Result<u32> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM person_recovery_codes WHERE person_id = ? AND used_at IS NULL",
    )
    .bind(person)
    .fetch_one(&mut **tx)
    .await?;
    Ok(u32::try_from(n).unwrap_or(0))
}

async fn replace_recovery_codes(
    tx: &mut Transaction<'static, Sqlite>,
    person: &str,
) -> Result<Vec<String>> {
    sqlx::query("DELETE FROM person_recovery_codes WHERE person_id = ?")
        .bind(person)
        .execute(&mut **tx)
        .await?;
    let codes = generate_recovery_codes();
    for code in &codes {
        let CodeInput::Recovery(normalized) = CodeInput::parse(code) else {
            unreachable!("generated recovery codes parse as recovery codes");
        };
        sqlx::query("INSERT INTO person_recovery_codes (person_id, code_hash) VALUES (?, ?)")
            .bind(person)
            .bind(recovery_hash(person, &normalized))
            .execute(&mut **tx)
            .await?;
    }
    Ok(codes)
}

/// Deletes the person's console sessions (except `keep`, the SHA-256 of
/// one session id) and sign-in challenges. Returns how many were deleted.
async fn revoke_sessions(
    tx: &mut Transaction<'static, Sqlite>,
    person: &str,
    keep: Option<&[u8]>,
) -> Result<u64> {
    let sessions = sqlx::query("DELETE FROM web_sessions WHERE user_id = ? AND id_hash IS NOT ?")
        .bind(person)
        .bind(keep)
        .execute(&mut **tx)
        .await?
        .rows_affected();
    let challenges = sqlx::query("DELETE FROM mfa_challenges WHERE person_id = ?")
        .bind(person)
        .execute(&mut **tx)
        .await?
        .rows_affected();
    Ok(sessions + challenges)
}

async fn delete_mfa(tx: &mut Transaction<'static, Sqlite>, person: &str) -> Result<bool> {
    let had = sqlx::query("DELETE FROM person_totp WHERE person_id = ?")
        .bind(person)
        .execute(&mut **tx)
        .await?
        .rows_affected()
        > 0;
    sqlx::query("DELETE FROM person_recovery_codes WHERE person_id = ?")
        .bind(person)
        .execute(&mut **tx)
        .await?;
    sqlx::query("DELETE FROM person_mfa_failures WHERE person_id = ?")
        .bind(person)
        .execute(&mut **tx)
        .await?;
    Ok(had)
}

/// Which codes an action accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Accept {
    TotpOrRecovery,
    TotpOnly,
}

/// The lockout end, if the person is locked out at `at`.
async fn locked_until(
    tx: &mut Transaction<'static, Sqlite>,
    person: &str,
    at: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>> {
    let until: Option<Option<DateTime<Utc>>> =
        sqlx::query_scalar("SELECT locked_until FROM person_mfa_failures WHERE person_id = ?")
            .bind(person)
            .fetch_optional(&mut **tx)
            .await?;
    Ok(until.flatten().filter(|u| *u > ts(at)))
}

/// Counts a failure; the [`MFA_MAX_FAILURES`]th consecutive one locks the
/// person out for [`MFA_LOCKOUT`] and resets the count.
async fn record_failure(
    tx: &mut Transaction<'static, Sqlite>,
    person: &str,
    at: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>> {
    let failures: i64 = sqlx::query_scalar(
        "INSERT INTO person_mfa_failures (person_id, failures) VALUES (?, 1)
         ON CONFLICT (person_id) DO UPDATE SET failures = failures + 1
         RETURNING failures",
    )
    .bind(person)
    .fetch_one(&mut **tx)
    .await?;
    if failures < MFA_MAX_FAILURES {
        return Ok(None);
    }
    let until = ts(at + MFA_LOCKOUT);
    sqlx::query(
        "UPDATE person_mfa_failures SET failures = 0, locked_until = ? WHERE person_id = ?",
    )
    .bind(until)
    .bind(person)
    .execute(&mut **tx)
    .await?;
    Ok(Some(until))
}

/// Checks `input` against the person's enabled 2FA inside `tx` (lockout,
/// TOTP replay, single-use recovery codes, failure count). The caller
/// commits `tx` whatever the outcome, so failures are counted.
async fn check_code(
    tx: &mut Transaction<'static, Sqlite>,
    master: &MasterKey,
    person: &str,
    input: &str,
    accept: Accept,
    at: DateTime<Utc>,
) -> Result<Guarded<Via>> {
    let Some(row) = totp_row(tx, person).await? else {
        return Ok(Guarded::NotEnabled);
    };
    if row.enabled_at.is_none() {
        return Ok(Guarded::NotEnabled);
    }
    if let Some(until) = locked_until(tx, person, at).await? {
        return Ok(Guarded::Locked(until));
    }
    let passed = match CodeInput::parse(input) {
        CodeInput::Totp(code) => {
            let secret = decrypt_secret(master, person, &row.encrypted_secret)?;
            match totp::verify(&secret, &code, at, row.last_used_step) {
                Some(step) => {
                    sqlx::query("UPDATE person_totp SET last_used_step = ? WHERE person_id = ?")
                        .bind(step)
                        .bind(person)
                        .execute(&mut **tx)
                        .await?;
                    Some(Via::Totp)
                }
                None => None,
            }
        }
        CodeInput::Recovery(code) if accept == Accept::TotpOrRecovery => {
            let used = sqlx::query(
                "UPDATE person_recovery_codes SET used_at = ?
                 WHERE person_id = ? AND code_hash = ? AND used_at IS NULL",
            )
            .bind(ts(at))
            .bind(person)
            .bind(recovery_hash(person, &code))
            .execute(&mut **tx)
            .await?
            .rows_affected();
            if used == 1 {
                Some(Via::RecoveryCode {
                    remaining: recovery_codes_left(tx, person).await?,
                })
            } else {
                None
            }
        }
        CodeInput::Recovery(_) | CodeInput::Invalid => None,
    };
    match passed {
        Some(via) => {
            sqlx::query("DELETE FROM person_mfa_failures WHERE person_id = ?")
                .bind(person)
                .execute(&mut **tx)
                .await?;
            Ok(Guarded::Done(via))
        }
        None => Ok(Guarded::Failed {
            locked_until: record_failure(tx, person, at).await?,
        }),
    }
}

impl MfaStore {
    pub(crate) fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// The person's 2FA state at `at`.
    pub async fn status(&self, person: &PersonId, at: DateTime<Utc>) -> Result<MfaStatus> {
        let mut tx = begin_write(&self.pool).await?;
        let status = match totp_row(&mut tx, person.as_str()).await? {
            None => MfaStatus::Off,
            Some(TotpRow {
                enabled_at: Some(enabled_at),
                ..
            }) => MfaStatus::On {
                enabled_at,
                recovery_codes_left: recovery_codes_left(&mut tx, person.as_str()).await?,
            },
            Some(row) if row.pending_since + MFA_SETUP_TTL > ts(at) => MfaStatus::Pending {
                since: row.pending_since,
            },
            Some(_) => MfaStatus::Off,
        };
        tx.commit().await?;
        Ok(status)
    }

    /// Whether the person has 2FA turned on (sign-in needs the second step).
    pub async fn is_enabled(&self, person: &PersonId) -> Result<bool> {
        let on: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM person_totp WHERE person_id = ? AND enabled_at IS NOT NULL",
        )
        .bind(person.as_str())
        .fetch_optional(&self.pool)
        .await?;
        Ok(on.is_some())
    }

    // ----- setup ---------------------------------------------------------

    /// Starts (or restarts) setting up 2FA with a fresh secret, returned for
    /// display. Fails with [`StoreError::Conflict`] when 2FA is already on.
    pub async fn start_setup(
        &self,
        master: &MasterKey,
        person: &PersonId,
        at: DateTime<Utc>,
    ) -> Result<SecretString> {
        let secret = totp::generate_secret();
        let encrypted = master.encrypt(secret.expose().as_bytes(), &secret_aad(person.as_str()))?;
        let mut tx = begin_write(&self.pool).await?;
        if let Some(TotpRow {
            enabled_at: Some(_),
            ..
        }) = totp_row(&mut tx, person.as_str()).await?
        {
            return Err(StoreError::Conflict("2FA is already turned on".into()));
        }
        sqlx::query(
            "INSERT INTO person_totp (person_id, encrypted_secret, enabled_at, pending_since, last_used_step)
             VALUES (?, ?, NULL, ?, NULL)
             ON CONFLICT (person_id) DO UPDATE SET
                 encrypted_secret = excluded.encrypted_secret,
                 pending_since = excluded.pending_since,
                 last_used_step = NULL",
        )
        .bind(person.as_str())
        .bind(encrypted)
        .bind(ts(at))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(secret)
    }

    /// The secret of the setup in progress (for showing it again), `None`
    /// when there is none or it lapsed.
    pub async fn pending_secret(
        &self,
        master: &MasterKey,
        person: &PersonId,
        at: DateTime<Utc>,
    ) -> Result<Option<SecretString>> {
        type Row = (Vec<u8>, DateTime<Utc>);
        let row: Option<Row> = sqlx::query_as(
            "SELECT encrypted_secret, pending_since FROM person_totp
             WHERE person_id = ? AND enabled_at IS NULL",
        )
        .bind(person.as_str())
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some((blob, since)) if since + MFA_SETUP_TTL > ts(at) => {
                Ok(Some(decrypt_secret(master, person.as_str(), &blob)?))
            }
            _ => Ok(None),
        }
    }

    /// Confirms the setup in progress with a code of its secret: turns 2FA
    /// on, creates the recovery codes and deletes the person's other
    /// sessions (all but `keep`, the SHA-256 of the current session id) and
    /// sign-in challenges.
    pub async fn confirm_setup(
        &self,
        master: &MasterKey,
        person: &PersonId,
        code: &str,
        keep: Option<&[u8]>,
        at: DateTime<Utc>,
    ) -> Result<ConfirmSetup> {
        let p = person.as_str();
        let mut tx = begin_write(&self.pool).await?;
        let row = match totp_row(&mut tx, p).await? {
            Some(row) if row.enabled_at.is_none() && row.pending_since + MFA_SETUP_TTL > ts(at) => {
                row
            }
            _ => return Ok(ConfirmSetup::NoSetup),
        };
        let CodeInput::Totp(code) = CodeInput::parse(code) else {
            return Ok(ConfirmSetup::WrongCode);
        };
        let secret = decrypt_secret(master, p, &row.encrypted_secret)?;
        let Some(step) = totp::verify(&secret, &code, at, None) else {
            return Ok(ConfirmSetup::WrongCode);
        };
        sqlx::query(
            "UPDATE person_totp SET enabled_at = ?, last_used_step = ? WHERE person_id = ?",
        )
        .bind(ts(at))
        .bind(step)
        .bind(p)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM person_mfa_failures WHERE person_id = ?")
            .bind(p)
            .execute(&mut *tx)
            .await?;
        let recovery_codes = replace_recovery_codes(&mut tx, p).await?;
        revoke_sessions(&mut tx, p, keep).await?;
        tx.commit().await?;
        Ok(ConfirmSetup::Enabled { recovery_codes })
    }

    // ----- codes ---------------------------------------------------------

    /// The second step of signing in: a TOTP code or an unused recovery
    /// code.
    pub async fn verify_login(
        &self,
        master: &MasterKey,
        person: &PersonId,
        input: &str,
        at: DateTime<Utc>,
    ) -> Result<Guarded<Via>> {
        let mut tx = begin_write(&self.pool).await?;
        let outcome = check_code(
            &mut tx,
            master,
            person.as_str(),
            input,
            Accept::TotpOrRecovery,
            at,
        )
        .await?;
        tx.commit().await?;
        Ok(outcome)
    }

    /// Why the person may not turn 2FA off now; empty when they may.
    pub async fn disable_blockers(&self, person: &PersonId) -> Result<Vec<DisableBlocker>> {
        let operator: Option<i64> =
            sqlx::query_scalar("SELECT 1 FROM platform_operators WHERE person_id = ?")
                .bind(person.as_str())
                .fetch_optional(&self.pool)
                .await?;
        Ok(operator
            .map(|_| DisableBlocker::Operator)
            .into_iter()
            .collect())
    }

    /// Turns 2FA off after checking a TOTP or recovery code: deletes the
    /// secret, the recovery codes and the failure count, and the person's
    /// other sessions (all but `keep`) and challenges. The caller checks
    /// [`MfaStore::disable_blockers`] first; a blocker that appeared since
    /// (an operator grant) is refused here with [`StoreError::Conflict`],
    /// before the code is checked.
    pub async fn disable(
        &self,
        master: &MasterKey,
        person: &PersonId,
        input: &str,
        keep: Option<&[u8]>,
        at: DateTime<Utc>,
    ) -> Result<Guarded<Via>> {
        let p = person.as_str();
        let mut tx = begin_write(&self.pool).await?;
        let operator: Option<i64> =
            sqlx::query_scalar("SELECT 1 FROM platform_operators WHERE person_id = ?")
                .bind(p)
                .fetch_optional(&mut *tx)
                .await?;
        if operator.is_some() {
            return Err(StoreError::Conflict(
                "a platform operator must keep 2FA".into(),
            ));
        }
        let outcome = check_code(&mut tx, master, p, input, Accept::TotpOrRecovery, at).await?;
        if let Guarded::Done(_) = outcome {
            delete_mfa(&mut tx, p).await?;
            revoke_sessions(&mut tx, p, keep).await?;
        }
        tx.commit().await?;
        Ok(outcome)
    }

    /// Replaces all recovery codes after checking a TOTP code (recovery
    /// codes are not accepted). Returns the new codes, shown once.
    pub async fn regenerate_recovery_codes(
        &self,
        master: &MasterKey,
        person: &PersonId,
        input: &str,
        at: DateTime<Utc>,
    ) -> Result<Guarded<Vec<String>>> {
        let p = person.as_str();
        let mut tx = begin_write(&self.pool).await?;
        let outcome = match check_code(&mut tx, master, p, input, Accept::TotpOnly, at).await? {
            Guarded::Done(_) => Guarded::Done(replace_recovery_codes(&mut tx, p).await?),
            Guarded::Failed { locked_until } => Guarded::Failed { locked_until },
            Guarded::Locked(until) => Guarded::Locked(until),
            Guarded::NotEnabled => Guarded::NotEnabled,
        };
        tx.commit().await?;
        Ok(outcome)
    }

    // ----- operator ------------------------------------------------------

    /// Removes the person's 2FA (secret, recovery codes, failure count),
    /// every console session and challenge of theirs (operator CLI, D7) and
    /// their platform operator role, which requires 2FA
    /// (console-operator-tools D4).
    pub async fn reset(&self, person: &PersonId) -> Result<ResetReport> {
        let p = person.as_str();
        let mut tx = begin_write(&self.pool).await?;
        let had_mfa = delete_mfa(&mut tx, p).await?;
        let sessions = revoke_sessions(&mut tx, p, None).await?;
        let was_operator = sqlx::query("DELETE FROM platform_operators WHERE person_id = ?")
            .bind(p)
            .execute(&mut *tx)
            .await?
            .rows_affected()
            > 0;
        tx.commit().await?;
        Ok(ResetReport {
            had_mfa,
            sessions,
            was_operator,
        })
    }

    // ----- challenges ----------------------------------------------------

    /// Stores a sign-in challenge (`id_hash` is the SHA-256 of its cookie)
    /// valid for [`MFA_CHALLENGE_TTL`]. Expired challenges are deleted on
    /// the way.
    pub async fn create_challenge(
        &self,
        id_hash: &[u8],
        person: &PersonId,
        csrf_token: &str,
        login_kind: IdentityKind,
        at: DateTime<Utc>,
    ) -> Result<()> {
        let at = ts(at);
        let mut tx = begin_write(&self.pool).await?;
        sqlx::query("DELETE FROM mfa_challenges WHERE expires_at <= ?")
            .bind(at)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO mfa_challenges (id_hash, person_id, csrf_token, login_kind, created_at, expires_at)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(id_hash)
        .bind(person.as_str())
        .bind(csrf_token)
        .bind(login_kind.as_str())
        .bind(at)
        .bind(at + MFA_CHALLENGE_TTL)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// The challenge with this id hash, regardless of expiry (the caller
    /// decides).
    pub async fn challenge(&self, id_hash: &[u8]) -> Result<Option<MfaChallenge>> {
        type Row = (String, String, String, DateTime<Utc>, DateTime<Utc>);
        let row: Option<Row> = sqlx::query_as(
            "SELECT person_id, csrf_token, login_kind, created_at, expires_at
             FROM mfa_challenges WHERE id_hash = ?",
        )
        .bind(id_hash)
        .fetch_optional(&self.pool)
        .await?;
        row.map(
            |(person_id, csrf_token, login_kind, created_at, expires_at)| {
                Ok(MfaChallenge {
                    person_id: PersonId::from_stored(person_id),
                    csrf_token,
                    login_kind: IdentityKind::parse(&login_kind).ok_or_else(|| {
                        StoreError::Corrupt(format!("challenge login kind {login_kind:?}"))
                    })?,
                    created_at,
                    expires_at,
                })
            },
        )
        .transpose()
    }

    /// Deletes a challenge. Returns whether it existed.
    pub async fn delete_challenge(&self, id_hash: &[u8]) -> Result<bool> {
        Ok(sqlx::query("DELETE FROM mfa_challenges WHERE id_hash = ?")
            .bind(id_hash)
            .execute(&self.pool)
            .await?
            .rows_affected()
            > 0)
    }

    /// Deletes expired challenges and lapsed setups. Returns the count.
    pub async fn purge(&self, at: DateTime<Utc>) -> Result<u64> {
        let at = ts(at);
        let mut tx = begin_write(&self.pool).await?;
        let challenges = sqlx::query("DELETE FROM mfa_challenges WHERE expires_at <= ?")
            .bind(at)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        let setups =
            sqlx::query("DELETE FROM person_totp WHERE enabled_at IS NULL AND pending_since <= ?")
                .bind(at - MFA_SETUP_TTL)
                .execute(&mut *tx)
                .await?
                .rows_affected();
        tx.commit().await?;
        Ok(challenges + setups)
    }
}

#[cfg(test)]
mod tests;
