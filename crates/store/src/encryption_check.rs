//! Checks that every value encrypted with the platform [`MasterKey`] can be
//! decrypted (prod-to-vps D3: `agentsd preflight`).
//!
//! Before a deployment or a host move the operator needs to know that the
//! master key the new process will use matches the database. The check
//! decrypts every stored ciphertext with its associated data, counts the
//! successes and failures per kind and immediately drops the plaintext: the
//! report never contains a secret, a ciphertext or a row identifier.

use std::fmt;

use sqlx::sqlite::SqlitePool;

use crate::crypto::MasterKey;
use crate::model_keys::KeyProvider;
use crate::{Result, Store};

/// One kind of value encrypted with the master key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EncryptedKind {
    /// `tenant_bots.encrypted_token`: tenants' own Discord bot tokens.
    DiscordBotToken,
    /// `tenant_model_keys.encrypted_key`: tenants' model API keys.
    TenantModelKey,
    /// `drive_credentials.encrypted_refresh_token`: Google Drive.
    DriveCredential,
    /// `calendar_credentials.encrypted_refresh_token`: Google Calendar.
    CalendarCredential,
    /// `github_connections.encrypted_refresh_token`: GitHub user
    /// authorization (github-connector D7).
    GithubCredential,
    /// `person_totp.encrypted_secret`: console 2FA secrets, enabled or being
    /// set up (console-totp-2fa D9).
    TotpSecret,
}

impl EncryptedKind {
    /// Every kind, in report order.
    pub const ALL: [EncryptedKind; 6] = [
        EncryptedKind::DiscordBotToken,
        EncryptedKind::TenantModelKey,
        EncryptedKind::DriveCredential,
        EncryptedKind::CalendarCredential,
        EncryptedKind::GithubCredential,
        EncryptedKind::TotpSecret,
    ];

    /// Stable name used in reports (the table it lives in).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DiscordBotToken => "tenant_bots",
            Self::TenantModelKey => "tenant_model_keys",
            Self::DriveCredential => "drive_credentials",
            Self::CalendarCredential => "calendar_credentials",
            Self::GithubCredential => "github_connections",
            Self::TotpSecret => "person_totp",
        }
    }
}

impl fmt::Display for EncryptedKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Decryption results of one [`EncryptedKind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecryptCount {
    pub kind: EncryptedKind,
    /// Values that decrypted to valid UTF-8.
    pub ok: u64,
    /// Values that did not decrypt (wrong key, corrupted data, mismatched
    /// associated data) or whose plaintext is not UTF-8.
    pub failed: u64,
}

/// Result of [`Store::check_encrypted_values`]: one entry per
/// [`EncryptedKind`], in [`EncryptedKind::ALL`] order (kinds without rows
/// report zero).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecryptReport {
    pub kinds: Vec<DecryptCount>,
}

impl DecryptReport {
    /// Total values that failed to decrypt.
    pub fn failed(&self) -> u64 {
        self.kinds.iter().map(|k| k.failed).sum()
    }

    /// Total values that decrypted.
    pub fn ok(&self) -> u64 {
        self.kinds.iter().map(|k| k.ok).sum()
    }

    /// The counts of `kind`.
    pub fn get(&self, kind: EncryptedKind) -> DecryptCount {
        self.kinds
            .iter()
            .copied()
            .find(|k| k.kind == kind)
            .unwrap_or(DecryptCount {
                kind,
                ok: 0,
                failed: 0,
            })
    }
}

/// Decrypts `blob` with `aad` and checks it is UTF-8 (as every reader of
/// these columns requires). The plaintext is dropped right away.
fn decrypts(key: &MasterKey, blob: &[u8], aad: &[u8]) -> bool {
    key.decrypt(blob, aad)
        .is_ok_and(|plain| std::str::from_utf8(&plain).is_ok())
}

async fn count_bot_tokens(pool: &SqlitePool, key: &MasterKey) -> Result<DecryptCount> {
    let rows: Vec<(String, Vec<u8>)> =
        sqlx::query_as("SELECT tenant_id, encrypted_token FROM tenant_bots")
            .fetch_all(pool)
            .await?;
    Ok(tally(
        EncryptedKind::DiscordBotToken,
        rows.iter()
            .map(|(tid, blob)| decrypts(key, blob, &crate::tenant::bot_aad(tid))),
    ))
}

async fn count_model_keys(pool: &SqlitePool, key: &MasterKey) -> Result<DecryptCount> {
    let rows: Vec<(String, String, Vec<u8>)> =
        sqlx::query_as("SELECT tenant_id, provider, encrypted_key FROM tenant_model_keys")
            .fetch_all(pool)
            .await?;
    Ok(tally(
        EncryptedKind::TenantModelKey,
        rows.iter().map(|(tid, provider, blob)| {
            KeyProvider::parse(provider)
                .is_some_and(|p| decrypts(key, blob, &crate::model_keys::key_aad(tid, p)))
        }),
    ))
}

async fn count_totp_secrets(pool: &SqlitePool, key: &MasterKey) -> Result<DecryptCount> {
    let rows: Vec<(String, Vec<u8>)> =
        sqlx::query_as("SELECT person_id, encrypted_secret FROM person_totp")
            .fetch_all(pool)
            .await?;
    Ok(tally(
        EncryptedKind::TotpSecret,
        rows.iter()
            .map(|(person, blob)| decrypts(key, blob, &crate::mfa::secret_aad(person))),
    ))
}

/// An agent-scoped credential table: `SELECT tenant_id, agent_key, blob`
/// and the associated data of a row.
type AgentCredentialTable = (&'static str, fn(&str, &str) -> Vec<u8>);

const DRIVE_TABLE: AgentCredentialTable = (
    "SELECT tenant_id, agent_key, encrypted_refresh_token FROM drive_credentials",
    crate::credentials::drive_aad,
);
const CALENDAR_TABLE: AgentCredentialTable = (
    "SELECT tenant_id, agent_key, encrypted_refresh_token FROM calendar_credentials",
    crate::calendar::calendar_aad,
);
const GITHUB_TABLE: AgentCredentialTable = (
    "SELECT tenant_id, agent_key, encrypted_refresh_token FROM github_connections",
    crate::github::github_aad,
);

async fn count_agent_credentials(
    pool: &SqlitePool,
    key: &MasterKey,
    kind: EncryptedKind,
    (sql, aad): AgentCredentialTable,
) -> Result<DecryptCount> {
    let rows: Vec<(String, String, Vec<u8>)> = sqlx::query_as(sql).fetch_all(pool).await?;
    Ok(tally(
        kind,
        rows.iter()
            .map(|(tid, akey, blob)| decrypts(key, blob, &aad(tid, akey))),
    ))
}

fn tally(kind: EncryptedKind, results: impl Iterator<Item = bool>) -> DecryptCount {
    let mut count = DecryptCount {
        kind,
        ok: 0,
        failed: 0,
    };
    for ok in results {
        if ok {
            count.ok += 1;
        } else {
            count.failed += 1;
        }
    }
    count
}

impl Store {
    /// Tries to decrypt every value stored encrypted with the master key
    /// (Discord bot tokens, tenant model keys, Google Drive and Calendar
    /// credentials, GitHub credentials, console 2FA secrets) with `key` and the value's associated data, and counts
    /// successes and failures per kind. Read-only; plaintexts are dropped
    /// immediately and never returned. Errors are database errors only: a
    /// value that does not decrypt is counted, not returned as an error.
    pub async fn check_encrypted_values(&self, key: &MasterKey) -> Result<DecryptReport> {
        let pool = &self.pool;
        let mut kinds = Vec::with_capacity(EncryptedKind::ALL.len());
        for kind in EncryptedKind::ALL {
            kinds.push(match kind {
                EncryptedKind::DiscordBotToken => count_bot_tokens(pool, key).await?,
                EncryptedKind::TenantModelKey => count_model_keys(pool, key).await?,
                EncryptedKind::DriveCredential => {
                    count_agent_credentials(pool, key, kind, DRIVE_TABLE).await?
                }
                EncryptedKind::CalendarCredential => {
                    count_agent_credentials(pool, key, kind, CALENDAR_TABLE).await?
                }
                EncryptedKind::GithubCredential => {
                    count_agent_credentials(pool, key, kind, GITHUB_TABLE).await?
                }
                EncryptedKind::TotpSecret => count_totp_secrets(pool, key).await?,
            });
        }
        Ok(DecryptReport { kinds })
    }

    /// The highest applied migration version (`None` on a database without
    /// migrations, which [`Store::open`] never returns).
    pub async fn schema_version(&self) -> Result<Option<i64>> {
        Ok(
            sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations WHERE success = 1")
                .fetch_one(&self.pool)
                .await?,
        )
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;

    use super::*;
    use crate::crypto::SecretString;
    use crate::model_keys::NewModelKey;
    use crate::tenant::NewBot;

    fn master(byte: u8) -> MasterKey {
        MasterKey::from_base64(&STANDARD.encode([byte; 32])).unwrap()
    }

    const BOT_TOKEN: &str = "MTIzNDU2Nzg5MDEyMzQ1Njc4.SECRET-bot-token-value";
    const MODEL_KEY: &str = "sk-ant-api03-SECRET-model-key-0123456789";
    const DRIVE_TOKEN: &str = "1//SECRET-drive-refresh-token";
    const CAL_TOKEN: &str = "1//SECRET-calendar-refresh-token";
    const GITHUB_TOKEN: &str = "ghr_SECRET-github-refresh-token";

    /// A store with one value of every kind, encrypted with `key`.
    async fn populated(key: &MasterKey) -> Store {
        let (store, agent) = crate::test_util::agent("ops").await;
        let tenant = store.tenant(agent.tenant_id());
        tenant
            .set_bot(
                key,
                &NewBot {
                    application_id: "app-1".into(),
                    bot_user_id: "user-1".into(),
                    bot_name: "bot".into(),
                    token: SecretString::new(BOT_TOKEN),
                },
            )
            .await
            .unwrap();
        tenant
            .set_model_key(
                key,
                &NewModelKey {
                    provider: KeyProvider::Anthropic,
                    key: SecretString::new(MODEL_KEY),
                    created_by: "owner".into(),
                },
            )
            .await
            .unwrap();
        agent
            .save_drive_credential(key, &SecretString::new(DRIVE_TOKEN), &["s".into()])
            .await
            .unwrap();
        agent
            .save_calendar_credential(key, &SecretString::new(CAL_TOKEN))
            .await
            .unwrap();
        agent
            .save_github_connection(
                key,
                &crate::GithubConnectionInfo {
                    installation_id: 1,
                    owner_login: "acme".into(),
                    owner_id: 2,
                    owner_type: crate::GithubOwnerType::Organization,
                    github_user_id: 3,
                },
                &SecretString::new(GITHUB_TOKEN),
            )
            .await
            .unwrap();
        store
            .mfa()
            .start_setup(key, &crate::PersonId::from_stored("owner"), crate::now())
            .await
            .unwrap();
        store
    }

    #[tokio::test]
    async fn every_kind_decrypts_with_the_right_key() {
        let key = master(7);
        let store = populated(&key).await;
        let report = store.check_encrypted_values(&key).await.unwrap();
        assert_eq!(report.kinds.len(), EncryptedKind::ALL.len());
        for kind in EncryptedKind::ALL {
            let c = report.get(kind);
            assert_eq!((c.ok, c.failed), (1, 0), "{kind}");
        }
        assert_eq!(report.failed(), 0);
        assert_eq!(report.ok(), 6);
    }

    #[tokio::test]
    async fn a_wrong_key_is_counted_per_kind_without_secrets() {
        let store = populated(&master(7)).await;
        let report = store.check_encrypted_values(&master(8)).await.unwrap();
        for kind in EncryptedKind::ALL {
            let c = report.get(kind);
            assert_eq!((c.ok, c.failed), (0, 1), "{kind}");
        }
        assert_eq!(report.failed(), 6);
        let shown = format!("{report:?}");
        for secret in [
            BOT_TOKEN,
            MODEL_KEY,
            DRIVE_TOKEN,
            CAL_TOKEN,
            GITHUB_TOKEN,
            "SECRET",
        ] {
            assert!(!shown.contains(secret), "report leaks {secret}");
        }
    }

    #[tokio::test]
    async fn a_moved_ciphertext_fails_its_associated_data() {
        let key = master(7);
        let store = populated(&key).await;
        // A second tenant's bot row carrying the first tenant's ciphertext.
        let other = store
            .operator()
            .create_tenant("t2", "owner2")
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO tenant_bots (tenant_id, application_id, bot_user_id, bot_name,
                encrypted_token, token_last4, status, updated_at)
             SELECT ?, 'app-2', 'user-2', 'bot2', encrypted_token, token_last4, status, updated_at
             FROM tenant_bots LIMIT 1",
        )
        .bind(other.id.to_string())
        .execute(store.pool())
        .await
        .unwrap();
        let report = store.check_encrypted_values(&key).await.unwrap();
        let bots = report.get(EncryptedKind::DiscordBotToken);
        assert_eq!((bots.ok, bots.failed), (1, 1));
        assert_eq!(report.failed(), 1);
    }

    #[tokio::test]
    async fn an_empty_database_reports_zero_and_a_schema_version() {
        let store = Store::open_in_memory().await.unwrap();
        let report = store.check_encrypted_values(&master(1)).await.unwrap();
        assert_eq!((report.ok(), report.failed()), (0, 0));
        assert!(store.schema_version().await.unwrap().unwrap() >= 28);
    }
}
