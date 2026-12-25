//! Google Drive OAuth credentials, scoped by agent and encrypted at rest.

use chrono::{DateTime, Utc};

use crate::agents::AgentStore;
use crate::crypto::{MasterKey, SecretString};
use crate::{Result, StoreError, now};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveCredential {
    pub refresh_token: SecretString,
    /// Granted OAuth scopes.
    pub scopes: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct CredentialRow {
    encrypted_refresh_token: Vec<u8>,
    scopes: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

/// Associated data binding a ciphertext to its owning agent, so a blob copied
/// into another agent's row fails to decrypt.
fn aad(agent: &AgentStore) -> Vec<u8> {
    drive_aad(&agent.tid, &agent.akey)
}

/// The associated data of a row from its raw ids (also used by
/// `encryption_check`).
pub(crate) fn drive_aad(tenant_id: &str, agent_key: &str) -> Vec<u8> {
    format!("drive_credentials:{tenant_id}:{agent_key}").into_bytes()
}

impl AgentStore {
    /// Saves (or replaces) `agent`'s Drive credential. Only the encrypted
    /// refresh token is persisted.
    pub async fn save_drive_credential(
        &self,
        key: &MasterKey,
        refresh_token: &SecretString,
        scopes: &[String],
    ) -> Result<()> {
        let encrypted = key.encrypt(refresh_token.expose().as_bytes(), &aad(self))?;
        let at = now();
        sqlx::query(
            "INSERT INTO drive_credentials
                (tenant_id, agent_key, encrypted_refresh_token, scopes, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?)
             ON CONFLICT (agent_key) DO UPDATE SET
                encrypted_refresh_token = excluded.encrypted_refresh_token,
                scopes = excluded.scopes,
                updated_at = excluded.updated_at",
        )
        .bind(&self.tid)
        .bind(&self.akey)
        .bind(encrypted)
        .bind(scopes.join(" "))
        .bind(at)
        .bind(at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Loads and decrypts `agent`'s Drive credential. A wrong master key
    /// yields [`StoreError::Crypto`].
    pub async fn drive_credential(&self, key: &MasterKey) -> Result<Option<DriveCredential>> {
        let Some(row) = sqlx::query_as::<_, CredentialRow>(
            "SELECT encrypted_refresh_token, scopes, created_at, updated_at
             FROM drive_credentials WHERE tenant_id = ? AND agent_key = ?",
        )
        .bind(&self.tid)
        .bind(&self.akey)
        .fetch_optional(&self.pool)
        .await?
        else {
            return Ok(None);
        };
        let plaintext = key.decrypt(&row.encrypted_refresh_token, &aad(self))?;
        let token = String::from_utf8(plaintext)
            .map_err(|_| StoreError::Corrupt("refresh token is not UTF-8".into()))?;
        Ok(Some(DriveCredential {
            refresh_token: SecretString::from(token),
            scopes: row.scopes.split_whitespace().map(str::to_owned).collect(),
            created_at: row.created_at,
            updated_at: row.updated_at,
        }))
    }

    /// Whether `agent` has a stored Drive credential (no decryption needed).
    pub async fn has_drive_credential(&self) -> Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM drive_credentials WHERE tenant_id = ? AND agent_key = ?)",
        )
        .bind(&self.tid)
        .bind(&self.akey)
        .fetch_one(&self.pool)
        .await?)
    }

    /// Deletes `agent`'s Drive credential. Returns whether one existed.
    pub async fn delete_drive_credential(&self) -> Result<bool> {
        let done =
            sqlx::query("DELETE FROM drive_credentials WHERE tenant_id = ? AND agent_key = ?")
                .bind(&self.tid)
                .bind(&self.akey)
                .execute(&self.pool)
                .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Atomically deletes `agent`'s Drive credential and file allow-list
    /// (used by `/drive disconnect`). Returns whether a credential existed.
    pub async fn disconnect_drive(&self) -> Result<bool> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let done =
            sqlx::query("DELETE FROM drive_credentials WHERE tenant_id = ? AND agent_key = ?")
                .bind(&self.tid)
                .bind(&self.akey)
                .execute(&mut *tx)
                .await?;
        sqlx::query("DELETE FROM drive_files WHERE tenant_id = ? AND agent_key = ?")
            .bind(&self.tid)
            .bind(&self.akey)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(done.rows_affected() > 0)
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;

    use super::*;
    use crate::DriveFileSource;
    use crate::crypto::CryptoError;
    use crate::test_util;

    const TOKEN: &str = "1//0g-very-secret-refresh-token";

    fn key(byte: u8) -> MasterKey {
        MasterKey::from_base64(&STANDARD.encode([byte; 32])).unwrap()
    }

    fn scopes() -> Vec<String> {
        vec!["https://www.googleapis.com/auth/drive.file".into()]
    }

    #[tokio::test]
    async fn save_load_round_trip() {
        let (_store, a) = test_util::agent("a").await;
        let k = key(1);

        assert_eq!(a.drive_credential(&k).await.unwrap(), None);
        assert!(!a.has_drive_credential().await.unwrap());
        a.save_drive_credential(&k, &SecretString::new(TOKEN), &scopes())
            .await
            .unwrap();
        let cred = a.drive_credential(&k).await.unwrap().unwrap();
        assert_eq!(cred.refresh_token.expose(), TOKEN);
        assert_eq!(cred.scopes, scopes());
        assert!(a.has_drive_credential().await.unwrap());

        // Replacing keeps a single row with the new token.
        a.save_drive_credential(&k, &SecretString::new("new"), &scopes())
            .await
            .unwrap();
        let cred = a.drive_credential(&k).await.unwrap().unwrap();
        assert_eq!(cred.refresh_token.expose(), "new");

        assert!(a.delete_drive_credential().await.unwrap());
        assert_eq!(a.drive_credential(&k).await.unwrap(), None);
    }

    #[tokio::test]
    async fn raw_row_contains_only_ciphertext() {
        let (store, a) = test_util::agent("a").await;
        a.save_drive_credential(&key(1), &SecretString::new(TOKEN), &scopes())
            .await
            .unwrap();

        let blob: Vec<u8> =
            sqlx::query_scalar("SELECT encrypted_refresh_token FROM drive_credentials")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert!(!blob.windows(TOKEN.len()).any(|w| w == TOKEN.as_bytes()));
        // nonce (12) + ciphertext (same length as plaintext) + tag (16)
        assert_eq!(blob.len(), 12 + TOKEN.len() + 16);

        let (text, hex): (String, String) = sqlx::query_as(
            "SELECT tenant_id || agent_key || scopes || created_at || updated_at,
                    hex(encrypted_refresh_token)
             FROM drive_credentials",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert!(!text.contains(TOKEN));
        let token_hex: String = TOKEN.bytes().map(|b| format!("{b:02X}")).collect();
        assert!(!hex.contains(&token_hex));
    }

    #[tokio::test]
    async fn wrong_key_is_an_error_not_a_panic() {
        let (_store, a) = test_util::agent("a").await;
        a.save_drive_credential(&key(1), &SecretString::new(TOKEN), &scopes())
            .await
            .unwrap();
        assert!(matches!(
            a.drive_credential(&key(2)).await,
            Err(StoreError::Crypto(CryptoError::Decrypt))
        ));
    }

    #[tokio::test]
    async fn ciphertext_moved_to_another_agent_does_not_decrypt() {
        let (store, a) = test_util::agent("a").await;
        let ts = store.tenant(a.tenant_id());
        let b = ts.create_agent(test_util::definition("b")).await.unwrap();
        let b = ts.agent(b.key).await.unwrap();
        let k = key(1);
        a.save_drive_credential(&k, &SecretString::new(TOKEN), &scopes())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO drive_credentials
             SELECT ?, tenant_id, encrypted_refresh_token, scopes, created_at, updated_at
             FROM drive_credentials WHERE agent_key = ?",
        )
        .bind(b.key().to_string())
        .bind(a.key().to_string())
        .execute(store.pool())
        .await
        .unwrap();
        assert!(matches!(
            b.drive_credential(&k).await,
            Err(StoreError::Crypto(CryptoError::Decrypt))
        ));
    }

    #[tokio::test]
    async fn disconnect_removes_credential_and_files() {
        let (_store, a) = test_util::agent("a").await;
        let k = key(1);
        a.save_drive_credential(&k, &SecretString::new(TOKEN), &scopes())
            .await
            .unwrap();
        a.add_drive_file("f", "F", "text/plain", DriveFileSource::Picked)
            .await
            .unwrap();
        assert!(a.disconnect_drive().await.unwrap());
        assert!(!a.has_drive_credential().await.unwrap());
        assert!(a.list_drive_files().await.unwrap().is_empty());
        assert!(!a.disconnect_drive().await.unwrap());
    }
}
