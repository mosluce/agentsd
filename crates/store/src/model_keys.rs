//! Tenant model API keys (tenant-byok-providers design D6) and the
//! credential source of usage rows (D7).
//!
//! Keys are encrypted with the platform [`MasterKey`]; the associated data
//! `tenant_model_keys:{tenant_id}:{provider}` binds each ciphertext to its
//! tenant and provider, so a ciphertext copied to another row fails to
//! decrypt. Only a display hint is kept in clear. Rows are removed with the
//! tenant (`ON DELETE CASCADE` from `tenants`).

use chrono::{DateTime, Utc};

use crate::crypto::{MasterKey, SecretString};
use crate::tenant::TenantStore;
use crate::usage::{
    AgentUsage, CallKind, UsageRecord, UsageSummary, by_agent_and_source, insert_usage,
    month_start, next_month_start, summarize_filtered,
};
use crate::{Result, StoreError, now};

/// Provider a tenant key is for. Stored as `anthropic` / `openai`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum KeyProvider {
    Anthropic,
    OpenAi,
}

impl KeyProvider {
    pub const ALL: [KeyProvider; 2] = [KeyProvider::Anthropic, KeyProvider::OpenAi];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "anthropic" => Some(Self::Anthropic),
            "openai" => Some(Self::OpenAi),
            _ => None,
        }
    }
}

/// Health of a registered key as last observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyStatus {
    Valid,
    /// The provider rejected the key or its account is out of quota during
    /// a run; shown in the console until replaced or a call succeeds.
    Invalid,
}

impl KeyStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Valid => "valid",
            Self::Invalid => "invalid",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        match s {
            "valid" => Ok(Self::Valid),
            "invalid" => Ok(Self::Invalid),
            other => Err(StoreError::Corrupt(format!("unknown key status {other:?}"))),
        }
    }
}

/// What a call made with a tenant key told about the key (for
/// [`key_status_after`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyCallOutcome {
    /// The provider accepted the call.
    Succeeded,
    /// The provider rejected the key (authentication failed).
    AuthFailed,
    /// The provider account of the key is out of quota or credit.
    QuotaExhausted,
    /// Any other failure; says nothing about the key.
    OtherFailure,
}

/// Reason stored with a key the provider rejected.
pub const KEY_REASON_AUTH_FAILED: &str = "the provider rejected the key (authentication failed)";
/// Reason stored with a key whose provider account is out of quota.
pub const KEY_REASON_QUOTA_EXHAUSTED: &str =
    "the provider account of the key is out of quota or credit";

/// The status change a tenant key needs after a call made with it, given
/// whether the key is currently marked invalid (tenant-byok-providers D6,
/// D7; shared by the chat loop and the image tool, image-generation D6):
/// an authentication or account-quota failure marks a valid key invalid
/// (with the reason to store), a success marks an invalid key valid again.
/// `None` when the status stays as it is.
pub fn key_status_after(
    marked_invalid: bool,
    outcome: KeyCallOutcome,
) -> Option<(KeyStatus, Option<&'static str>)> {
    match outcome {
        KeyCallOutcome::Succeeded if marked_invalid => Some((KeyStatus::Valid, None)),
        KeyCallOutcome::AuthFailed if !marked_invalid => {
            Some((KeyStatus::Invalid, Some(KEY_REASON_AUTH_FAILED)))
        }
        KeyCallOutcome::QuotaExhausted if !marked_invalid => {
            Some((KeyStatus::Invalid, Some(KEY_REASON_QUOTA_EXHAUSTED)))
        }
        _ => None,
    }
}

/// Input for [`TenantStore::set_model_key`]; the key must already have been
/// validated against its provider.
#[derive(Debug, Clone)]
pub struct NewModelKey {
    pub provider: KeyProvider,
    pub key: SecretString,
    /// Discord user id of the member who registered it.
    pub created_by: String,
}

/// What may be shown about a registered key: never the key itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelKeyInfo {
    pub provider: KeyProvider,
    /// Prefix up to the first `-` segment, an ellipsis and the last four
    /// characters (e.g. `sk-proj-…a1b2`); keys of 12 characters or fewer
    /// show only `…` and the last four.
    ///
    /// Precisely: the prefix is the first `-`-terminated segment when it has
    /// at most 4 characters (`sk-`), extended by a following segment of 1–8
    /// lowercase ASCII letters and its `-` (`sk-ant-`, `sk-proj-`,
    /// `sk-svcacct-`); it is dropped unless at least 8 characters stay hidden
    /// between it and the last four. Keys of 4 characters or fewer show only
    /// `…`.
    pub hint: String,
    /// Increases on every replacement (starts at 1).
    pub version: i64,
    pub status: KeyStatus,
    /// Short diagnostic text for `Invalid` (never contains the key).
    pub status_reason: Option<String>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// A decrypted key. **Platform use only** (building a provider for a run).
#[derive(Debug, Clone)]
pub struct ModelKeySecret {
    pub provider: KeyProvider,
    pub key: SecretString,
    pub version: i64,
}

/// Whose credentials paid for a model call. Stored as `platform` / `tenant`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CredentialSource {
    /// The platform's provider; counts toward the tenant's monthly quota.
    #[default]
    Platform,
    /// The tenant's own API key; does not count toward the quota.
    Tenant,
}

impl CredentialSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Platform => "platform",
            Self::Tenant => "tenant",
        }
    }
}

/// Extra fields of a usage row beyond [`UsageRecord`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsageMeta {
    pub source: CredentialSource,
    /// `false` when the price table had no entry (cost is then 0).
    pub priced: bool,
}

impl Default for UsageMeta {
    fn default() -> Self {
        Self {
            source: CredentialSource::Platform,
            priced: true,
        }
    }
}

/// Usage of one agent with one credential source over a period.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcedAgentUsage {
    pub source: CredentialSource,
    pub usage: AgentUsage,
    /// Calls of this group recorded without a price.
    pub unpriced_calls: u64,
}

/// Associated data binding a key ciphertext to its tenant and provider.
pub(crate) fn key_aad(tenant: &str, provider: KeyProvider) -> Vec<u8> {
    format!("tenant_model_keys:{tenant}:{}", provider.as_str()).into_bytes()
}

/// The display hint of `key` (see [`ModelKeyInfo::hint`]).
pub(crate) fn key_hint(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    let n = chars.len();
    if n <= 4 {
        return "…".into();
    }
    let last4: String = chars[n - 4..].iter().collect();
    if n <= 12 {
        return format!("…{last4}");
    }
    let prefix = hint_prefix(&chars);
    if prefix.len() + 4 + 8 <= n {
        let prefix: String = prefix.iter().collect();
        format!("{prefix}…{last4}")
    } else {
        format!("…{last4}")
    }
}

fn hint_prefix(chars: &[char]) -> &[char] {
    let Some(first) = chars.iter().position(|&c| c == '-') else {
        return &[];
    };
    if first == 0 || first > 4 {
        return &[];
    }
    let mut end = first + 1;
    let rest = &chars[end..];
    if let Some(len) = rest.iter().position(|&c| c == '-')
        && (1..=8).contains(&len)
        && rest[..len].iter().all(|c| c.is_ascii_lowercase())
    {
        end += len + 1;
    }
    &chars[..end]
}

#[derive(sqlx::FromRow)]
struct KeyRow {
    provider: String,
    key_hint: String,
    key_version: i64,
    status: String,
    status_reason: Option<String>,
    created_by: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl KeyRow {
    fn into_info(self) -> Result<ModelKeyInfo> {
        Ok(ModelKeyInfo {
            provider: KeyProvider::parse(&self.provider).ok_or_else(|| {
                StoreError::Corrupt(format!("unknown key provider {:?}", self.provider))
            })?,
            hint: self.key_hint,
            version: self.key_version,
            status: KeyStatus::parse(&self.status)?,
            status_reason: self.status_reason,
            created_by: self.created_by,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

const KEY_COLUMNS: &str = "provider, key_hint, key_version, status, status_reason, created_by,
                           created_at, updated_at";

impl TenantStore {
    // ----- model keys ---------------------------------------------------

    /// Registers or replaces this tenant's key for `key.provider`, stored
    /// encrypted (AAD `tenant_model_keys:{tenant_id}:{provider}`). A
    /// replacement increments the version and resets the status to valid.
    ///
    /// `created_by` / `created_at` describe the registration of the key now
    /// stored (a replacement overwrites them). [`StoreError::NotFound`] if
    /// the tenant does not exist; [`StoreError::InvalidArgument`] for an
    /// empty key.
    pub async fn set_model_key(
        &self,
        master: &MasterKey,
        key: &NewModelKey,
    ) -> Result<ModelKeyInfo> {
        let secret = key.key.expose();
        if secret.is_empty() {
            return Err(StoreError::InvalidArgument("empty model key".into()));
        }
        let encrypted = master.encrypt(secret.as_bytes(), &key_aad(&self.tid, key.provider))?;
        let at = now();
        let sql = format!(
            "INSERT INTO tenant_model_keys (tenant_id, provider, encrypted_key, key_hint,
                key_version, status, status_reason, created_by, created_at, updated_at)
             VALUES (?, ?, ?, ?, 1, 'valid', NULL, ?, ?, ?)
             ON CONFLICT (tenant_id, provider) DO UPDATE SET
                encrypted_key = excluded.encrypted_key,
                key_hint = excluded.key_hint,
                key_version = tenant_model_keys.key_version + 1,
                status = 'valid',
                status_reason = NULL,
                created_by = excluded.created_by,
                created_at = excluded.created_at,
                updated_at = excluded.updated_at
             RETURNING {KEY_COLUMNS}"
        );
        let res: std::result::Result<KeyRow, sqlx::Error> =
            sqlx::query_as(sqlx::AssertSqlSafe(sql))
                .bind(&self.tid)
                .bind(key.provider.as_str())
                .bind(encrypted)
                .bind(key_hint(secret))
                .bind(&key.created_by)
                .bind(at)
                .bind(at)
                .fetch_one(&self.pool)
                .await;
        match res {
            Ok(row) => row.into_info(),
            Err(e) if crate::is_foreign_key_violation(&e) => {
                Err(StoreError::NotFound("tenant".into()))
            }
            Err(e) => Err(e.into()),
        }
    }

    /// This tenant's registered keys, without the keys, in
    /// [`KeyProvider::ALL`] order.
    pub async fn model_keys(&self) -> Result<Vec<ModelKeyInfo>> {
        let sql = format!("SELECT {KEY_COLUMNS} FROM tenant_model_keys WHERE tenant_id = ?");
        let rows: Vec<KeyRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(&self.tid)
            .fetch_all(&self.pool)
            .await?;
        let mut keys = rows
            .into_iter()
            .map(KeyRow::into_info)
            .collect::<Result<Vec<_>>>()?;
        keys.sort_by_key(|k| k.provider);
        Ok(keys)
    }

    /// The registered key for `provider`, without the key.
    pub async fn model_key(&self, provider: KeyProvider) -> Result<Option<ModelKeyInfo>> {
        let sql = format!(
            "SELECT {KEY_COLUMNS} FROM tenant_model_keys WHERE tenant_id = ? AND provider = ?"
        );
        let row: Option<KeyRow> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(&self.tid)
            .bind(provider.as_str())
            .fetch_optional(&self.pool)
            .await?;
        row.map(KeyRow::into_info).transpose()
    }

    /// The decrypted key for `provider`. **Platform use only.**
    pub async fn model_key_secret(
        &self,
        master: &MasterKey,
        provider: KeyProvider,
    ) -> Result<Option<ModelKeySecret>> {
        let row: Option<(Vec<u8>, i64)> = sqlx::query_as(
            "SELECT encrypted_key, key_version FROM tenant_model_keys
             WHERE tenant_id = ? AND provider = ?",
        )
        .bind(&self.tid)
        .bind(provider.as_str())
        .fetch_optional(&self.pool)
        .await?;
        let Some((blob, version)) = row else {
            return Ok(None);
        };
        let plaintext = master.decrypt(&blob, &key_aad(&self.tid, provider))?;
        let key = String::from_utf8(plaintext)
            .map_err(|_| StoreError::Corrupt("model key is not UTF-8".into()))?;
        Ok(Some(ModelKeySecret {
            provider,
            key: SecretString::from(key),
            version,
        }))
    }

    /// Removes the key for `provider`; `false` when none was registered.
    pub async fn remove_model_key(&self, provider: KeyProvider) -> Result<bool> {
        let done =
            sqlx::query("DELETE FROM tenant_model_keys WHERE tenant_id = ? AND provider = ?")
                .bind(&self.tid)
                .bind(provider.as_str())
                .execute(&self.pool)
                .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Updates the status of the key for `provider`, but only while it is
    /// still at `version` (a replaced key is left alone). Returns whether a
    /// row changed. Setting the status it already has changes nothing.
    ///
    /// `reason` is stored only with [`KeyStatus::Invalid`] (it is cleared
    /// with `Valid`); it must not contain the key.
    pub async fn set_model_key_status(
        &self,
        provider: KeyProvider,
        version: i64,
        status: KeyStatus,
        reason: Option<&str>,
    ) -> Result<bool> {
        let reason = match status {
            KeyStatus::Valid => None,
            KeyStatus::Invalid => reason,
        };
        let done = sqlx::query(
            "UPDATE tenant_model_keys SET status = ?, status_reason = ?, updated_at = ?
             WHERE tenant_id = ? AND provider = ? AND key_version = ? AND status <> ?",
        )
        .bind(status.as_str())
        .bind(reason)
        .bind(now())
        .bind(&self.tid)
        .bind(provider.as_str())
        .bind(version)
        .bind(status.as_str())
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    // ----- usage by credential source ------------------------------------

    /// Like [`TenantStore::record_usage`] (which records a priced platform
    /// call) with an explicit credential source and priced flag.
    pub async fn record_usage_with(&self, record: &UsageRecord, meta: UsageMeta) -> Result<()> {
        insert_usage(&self.pool, &self.tid, record, meta, CallKind::Turn).await
    }

    /// Like [`TenantStore::record_usage_with`] with an explicit call kind
    /// (conversation-compaction D6: compaction calls are `Compaction`).
    pub async fn record_usage_kind(
        &self,
        record: &UsageRecord,
        meta: UsageMeta,
        kind: CallKind,
    ) -> Result<()> {
        insert_usage(&self.pool, &self.tid, record, meta, kind).await
    }

    /// This tenant's usage with `source` in the UTC calendar month
    /// containing `at` (the quota uses `Platform`).
    pub async fn month_usage_by_source(
        &self,
        at: DateTime<Utc>,
        source: CredentialSource,
    ) -> Result<UsageSummary> {
        summarize_filtered(
            &self.pool,
            &self.tid,
            None,
            Some(source),
            month_start(at),
            next_month_start(at),
        )
        .await
    }

    /// This tenant's usage in `[from, to)` per agent and credential source,
    /// sorted by agent key, then platform before tenant.
    pub async fn usage_by_agent_and_source(
        &self,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<SourcedAgentUsage>> {
        by_agent_and_source(&self.pool, &self.tid, from, to).await
    }
}

#[cfg(test)]
mod tests {
    use super::{KeyCallOutcome as O, KeyStatus, key_hint, key_status_after};

    #[test]
    fn key_status_transitions() {
        // A valid key: failures about the key mark it invalid once.
        assert_eq!(
            key_status_after(false, O::AuthFailed),
            Some((KeyStatus::Invalid, Some(super::KEY_REASON_AUTH_FAILED)))
        );
        assert_eq!(
            key_status_after(false, O::QuotaExhausted),
            Some((KeyStatus::Invalid, Some(super::KEY_REASON_QUOTA_EXHAUSTED)))
        );
        assert_eq!(key_status_after(false, O::Succeeded), None);
        assert_eq!(key_status_after(false, O::OtherFailure), None);
        // An invalid key: only a success changes it.
        assert_eq!(
            key_status_after(true, O::Succeeded),
            Some((KeyStatus::Valid, None))
        );
        assert_eq!(key_status_after(true, O::AuthFailed), None);
        assert_eq!(key_status_after(true, O::QuotaExhausted), None);
        assert_eq!(key_status_after(true, O::OtherFailure), None);
    }

    #[test]
    fn hints() {
        assert_eq!(key_hint("sk-proj-AbCdEfGhIjKlMnOpa1b2"), "sk-proj-…a1b2");
        assert_eq!(
            key_hint("sk-ant-api03-FAKE0123456789abcdefWXYZ"),
            "sk-ant-…WXYZ"
        );
        assert_eq!(
            key_hint("sk-svcacct-FAKE0123456789abcdef9876"),
            "sk-svcacct-…9876"
        );
        assert_eq!(key_hint("sk-FAKE0123456789abcdef4321"), "sk-…4321");
        // A random-looking body segment is not part of the prefix.
        assert_eq!(key_hint("sk-AbC1-0123456789abcdef4321"), "sk-…4321");
        assert_eq!(key_hint("nodashesFAKE0123456789"), "…6789");
        assert_eq!(key_hint("sk-ant-abcd1234"), "…1234");
        assert_eq!(key_hint("short-key123"), "…y123");
        assert_eq!(key_hint("abcd"), "…");
        // Prefix dropped when too little would stay hidden.
        assert_eq!(key_hint("sk-svcacct-abcdefgh"), "…efgh");
    }
}
