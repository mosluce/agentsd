//! GitHub connector state, scoped by agent (github-connector D7): the
//! connection to a verified GitHub App installation (the authorizing user's
//! refresh token encrypted at rest) and the repos the agent created.

use crate::agents::AgentStore;
use crate::crypto::{MasterKey, SecretString};
use crate::{Result, StoreError, now};

/// Most repos one agent may record (github-connector spec).
pub const MAX_AGENT_GITHUB_REPOS: usize = 20;

/// Kind of GitHub account an installation belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GithubOwnerType {
    User,
    Organization,
}

impl GithubOwnerType {
    /// GitHub's spelling (`account.type`), also the stored value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "User",
            Self::Organization => "Organization",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "User" => Some(Self::User),
            "Organization" => Some(Self::Organization),
            _ => None,
        }
    }
}

/// Visibility of a repo the agent created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoVisibility {
    Private,
    Public,
}

impl RepoVisibility {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::Public => "public",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "private" => Some(Self::Private),
            "public" => Some(Self::Public),
            _ => None,
        }
    }
}

/// The non-secret part of an agent's GitHub connection: where its repos
/// are created (no decryption needed, e.g. for the console).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubConnectionInfo {
    pub installation_id: i64,
    pub owner_login: String,
    pub owner_id: i64,
    pub owner_type: GithubOwnerType,
    pub github_user_id: i64,
}

/// An agent's GitHub connection with the decrypted user refresh token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubConnection {
    pub info: GithubConnectionInfo,
    pub refresh_token: SecretString,
}

/// A repo the agent created at GitHub and the platform recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentGithubRepo {
    /// GitHub's numeric repo id (stable across renames and transfers).
    pub repo_id: i64,
    /// Last known `owner/name`.
    pub full_name: String,
    pub visibility: RepoVisibility,
    /// Pages site URL, once Pages was enabled by the agent.
    pub pages_url: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// Outcome of [`AgentStore::insert_agent_github_repo`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GithubRepoInsert {
    Inserted,
    /// The agent already records [`MAX_AGENT_GITHUB_REPOS`] repos.
    LimitReached,
    /// The repo id is already recorded for this agent (nothing changed).
    AlreadyRecorded,
}

/// Associated data binding a ciphertext to its owning agent, so a blob copied
/// into another agent's row fails to decrypt.
fn aad(agent: &AgentStore) -> Vec<u8> {
    github_aad(&agent.tid, &agent.akey)
}

/// The associated data of a row from its raw ids (also used by
/// `encryption_check`).
pub(crate) fn github_aad(tenant_id: &str, agent_key: &str) -> Vec<u8> {
    format!("github_connections:{tenant_id}:{agent_key}").into_bytes()
}

impl AgentStore {
    /// Saves (or replaces) the agent's GitHub connection. Only the encrypted
    /// refresh token is persisted; the repo list is untouched.
    pub async fn save_github_connection(
        &self,
        master_key: &MasterKey,
        info: &GithubConnectionInfo,
        refresh_token: &SecretString,
    ) -> Result<()> {
        let encrypted = master_key.encrypt(refresh_token.expose().as_bytes(), &aad(self))?;
        let at = now();
        sqlx::query(
            "INSERT INTO github_connections
                (tenant_id, agent_key, installation_id, owner_login, owner_id, owner_type,
                 github_user_id, encrypted_refresh_token, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT (agent_key) DO UPDATE SET
                installation_id = excluded.installation_id,
                owner_login = excluded.owner_login,
                owner_id = excluded.owner_id,
                owner_type = excluded.owner_type,
                github_user_id = excluded.github_user_id,
                encrypted_refresh_token = excluded.encrypted_refresh_token,
                updated_at = excluded.updated_at",
        )
        .bind(&self.tid)
        .bind(&self.akey)
        .bind(info.installation_id)
        .bind(&info.owner_login)
        .bind(info.owner_id)
        .bind(info.owner_type.as_str())
        .bind(info.github_user_id)
        .bind(encrypted)
        .bind(at)
        .bind(at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Replaces the stored refresh token after a refresh (GitHub rotates it
    /// on every use, github-connector D3). Returns `false` when the agent has
    /// no connection any more (disconnected meanwhile): the new token is not
    /// stored and must not be used.
    pub async fn update_github_refresh_token(
        &self,
        master_key: &MasterKey,
        refresh_token: &SecretString,
    ) -> Result<bool> {
        let encrypted = master_key.encrypt(refresh_token.expose().as_bytes(), &aad(self))?;
        let done = sqlx::query(
            "UPDATE github_connections SET encrypted_refresh_token = ?, updated_at = ?
             WHERE tenant_id = ? AND agent_key = ?",
        )
        .bind(encrypted)
        .bind(now())
        .bind(&self.tid)
        .bind(&self.akey)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// The agent's GitHub connection without decrypting anything.
    pub async fn github_connection_info(&self) -> Result<Option<GithubConnectionInfo>> {
        Ok(self.github_row().await?.map(|(info, _)| info))
    }

    /// Loads and decrypts the agent's GitHub connection. A wrong master key
    /// yields [`StoreError::Crypto`].
    pub async fn github_connection(
        &self,
        master_key: &MasterKey,
    ) -> Result<Option<GithubConnection>> {
        let Some((info, blob)) = self.github_row().await? else {
            return Ok(None);
        };
        let plaintext = master_key.decrypt(&blob, &aad(self))?;
        let token = String::from_utf8(plaintext)
            .map_err(|_| StoreError::Corrupt("refresh token is not UTF-8".into()))?;
        Ok(Some(GithubConnection {
            info,
            refresh_token: SecretString::from(token),
        }))
    }

    async fn github_row(&self) -> Result<Option<(GithubConnectionInfo, Vec<u8>)>> {
        type Row = (i64, String, i64, String, i64, Vec<u8>);
        let row: Option<Row> = sqlx::query_as(
            "SELECT installation_id, owner_login, owner_id, owner_type, github_user_id,
                    encrypted_refresh_token
             FROM github_connections WHERE tenant_id = ? AND agent_key = ?",
        )
        .bind(&self.tid)
        .bind(&self.akey)
        .fetch_optional(&self.pool)
        .await?;
        let Some((installation_id, owner_login, owner_id, owner_type, github_user_id, blob)) = row
        else {
            return Ok(None);
        };
        let owner_type = GithubOwnerType::parse(&owner_type).ok_or_else(|| {
            StoreError::Corrupt(format!("unknown GitHub owner type {owner_type}"))
        })?;
        Ok(Some((
            GithubConnectionInfo {
                installation_id,
                owner_login,
                owner_id,
                owner_type,
                github_user_id,
            },
            blob,
        )))
    }

    /// Deletes the agent's GitHub connection (the repo list is kept).
    /// Returns whether one existed.
    pub async fn delete_github_connection(&self) -> Result<bool> {
        let done =
            sqlx::query("DELETE FROM github_connections WHERE tenant_id = ? AND agent_key = ?")
                .bind(&self.tid)
                .bind(&self.akey)
                .execute(&self.pool)
                .await?;
        Ok(done.rows_affected() > 0)
    }

    /// The agent's recorded repos, oldest first.
    pub async fn agent_github_repos(&self) -> Result<Vec<AgentGithubRepo>> {
        list_repos(&self.pool, self).await
    }

    /// One recorded repo by GitHub repo id.
    pub async fn agent_github_repo(&self, repo_id: i64) -> Result<Option<AgentGithubRepo>> {
        Ok(self
            .agent_github_repos()
            .await?
            .into_iter()
            .find(|r| r.repo_id == repo_id))
    }

    /// One recorded repo by its last known `owner/name`, compared without
    /// regard to ASCII case (GitHub names are case-insensitive).
    pub async fn agent_github_repo_by_name(
        &self,
        full_name: &str,
    ) -> Result<Option<AgentGithubRepo>> {
        Ok(self
            .agent_github_repos()
            .await?
            .into_iter()
            .find(|r| r.full_name.eq_ignore_ascii_case(full_name.trim())))
    }

    /// Records a repo the agent just created at GitHub. Refuses past
    /// [`MAX_AGENT_GITHUB_REPOS`] (checked in the same write transaction).
    pub async fn insert_agent_github_repo(
        &self,
        repo_id: i64,
        full_name: &str,
        visibility: RepoVisibility,
    ) -> Result<GithubRepoInsert> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let existing = list_repos(&mut *tx, self).await?;
        if existing.iter().any(|r| r.repo_id == repo_id) {
            return Ok(GithubRepoInsert::AlreadyRecorded);
        }
        if existing.len() >= MAX_AGENT_GITHUB_REPOS {
            return Ok(GithubRepoInsert::LimitReached);
        }
        let at = now();
        sqlx::query(
            "INSERT INTO agent_github_repos
                (tenant_id, agent_key, repo_id, full_name, visibility, pages_url,
                 created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, NULL, ?, ?)",
        )
        .bind(&self.tid)
        .bind(&self.akey)
        .bind(repo_id)
        .bind(full_name)
        .bind(visibility.as_str())
        .bind(at)
        .bind(at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(GithubRepoInsert::Inserted)
    }

    /// Records the current `owner/name` and visibility of a repo (after a
    /// rename, transfer or visibility change at GitHub). Returns whether
    /// the repo is recorded for this agent.
    pub async fn update_agent_github_repo(
        &self,
        repo_id: i64,
        full_name: &str,
        visibility: RepoVisibility,
    ) -> Result<bool> {
        let done = sqlx::query(
            "UPDATE agent_github_repos SET full_name = ?, visibility = ?, updated_at = ?
             WHERE tenant_id = ? AND agent_key = ? AND repo_id = ?",
        )
        .bind(full_name)
        .bind(visibility.as_str())
        .bind(now())
        .bind(&self.tid)
        .bind(&self.akey)
        .bind(repo_id)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Records (or clears) the Pages site URL of a repo. Returns whether the
    /// repo is recorded for this agent.
    pub async fn set_agent_github_repo_pages(
        &self,
        repo_id: i64,
        pages_url: Option<&str>,
    ) -> Result<bool> {
        let done = sqlx::query(
            "UPDATE agent_github_repos SET pages_url = ?, updated_at = ?
             WHERE tenant_id = ? AND agent_key = ? AND repo_id = ?",
        )
        .bind(pages_url)
        .bind(now())
        .bind(&self.tid)
        .bind(&self.akey)
        .bind(repo_id)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Forgets one of the agent's repos (the repo stays at GitHub). Returns
    /// whether it was recorded.
    pub async fn remove_agent_github_repo(&self, repo_id: i64) -> Result<bool> {
        let done = sqlx::query(
            "DELETE FROM agent_github_repos WHERE tenant_id = ? AND agent_key = ? AND repo_id = ?",
        )
        .bind(&self.tid)
        .bind(&self.akey)
        .bind(repo_id)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }
}

/// `repo_id, full_name, visibility, pages_url, created_at`.
type RepoRow = (
    i64,
    String,
    String,
    Option<String>,
    chrono::DateTime<chrono::Utc>,
);

/// The agent's repos, oldest first (ties by repo id).
async fn list_repos<'e, E>(executor: E, agent: &AgentStore) -> Result<Vec<AgentGithubRepo>>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let rows: Vec<RepoRow> = sqlx::query_as(
        "SELECT repo_id, full_name, visibility, pages_url, created_at
         FROM agent_github_repos WHERE tenant_id = ? AND agent_key = ?
         ORDER BY created_at, repo_id",
    )
    .bind(&agent.tid)
    .bind(&agent.akey)
    .fetch_all(executor)
    .await?;
    rows.into_iter()
        .map(|(repo_id, full_name, visibility, pages_url, created_at)| {
            let visibility = RepoVisibility::parse(&visibility).ok_or_else(|| {
                StoreError::Corrupt(format!("unknown repo visibility {visibility}"))
            })?;
            Ok(AgentGithubRepo {
                repo_id,
                full_name,
                visibility,
                pages_url,
                created_at,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;

    use super::*;
    use crate::crypto::CryptoError;
    use crate::test_util;

    const TOKEN: &str = "ghr_SECRET-github-refresh-token";

    fn key(byte: u8) -> MasterKey {
        MasterKey::from_base64(&STANDARD.encode([byte; 32])).unwrap()
    }

    fn info(installation_id: i64, owner: &str) -> GithubConnectionInfo {
        GithubConnectionInfo {
            installation_id,
            owner_login: owner.into(),
            owner_id: 42,
            owner_type: GithubOwnerType::Organization,
            github_user_id: 7,
        }
    }

    #[tokio::test]
    async fn connection_round_trip_and_ciphertext_only() {
        let (store, a) = test_util::agent("a").await;
        let k = key(1);
        assert_eq!(a.github_connection(&k).await.unwrap(), None);
        assert_eq!(a.github_connection_info().await.unwrap(), None);

        a.save_github_connection(&k, &info(100, "acme"), &SecretString::new(TOKEN))
            .await
            .unwrap();
        let c = a.github_connection(&k).await.unwrap().unwrap();
        assert_eq!(c.info, info(100, "acme"));
        assert_eq!(c.refresh_token.expose(), TOKEN);
        assert_eq!(
            a.github_connection_info().await.unwrap(),
            Some(info(100, "acme"))
        );

        let blob: Vec<u8> =
            sqlx::query_scalar("SELECT encrypted_refresh_token FROM github_connections")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert!(!blob.windows(TOKEN.len()).any(|w| w == TOKEN.as_bytes()));

        // Reconnecting to another owner replaces the row.
        a.save_github_connection(&k, &info(200, "alice"), &SecretString::new("ghr_new"))
            .await
            .unwrap();
        let c = a.github_connection(&k).await.unwrap().unwrap();
        assert_eq!(c.info.owner_login, "alice");
        assert_eq!(c.refresh_token.expose(), "ghr_new");

        assert!(
            a.update_github_refresh_token(&k, &SecretString::new("ghr_rotated"))
                .await
                .unwrap()
        );
        let c = a.github_connection(&k).await.unwrap().unwrap();
        assert_eq!(c.refresh_token.expose(), "ghr_rotated");
        assert_eq!(c.info.installation_id, 200);

        assert!(a.delete_github_connection().await.unwrap());
        assert!(!a.delete_github_connection().await.unwrap());
        assert_eq!(a.github_connection(&k).await.unwrap(), None);
        // A refresh finishing after a disconnect stores nothing.
        assert!(
            !a.update_github_refresh_token(&k, &SecretString::new("ghr_late"))
                .await
                .unwrap()
        );
        assert_eq!(a.github_connection(&k).await.unwrap(), None);
    }

    #[tokio::test]
    async fn wrong_key_is_an_error() {
        let (_store, a) = test_util::agent("a").await;
        a.save_github_connection(&key(1), &info(1, "o"), &SecretString::new(TOKEN))
            .await
            .unwrap();
        assert!(matches!(
            a.github_connection(&key(2)).await,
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
        a.save_github_connection(&k, &info(1, "o"), &SecretString::new(TOKEN))
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO github_connections
             SELECT ?, tenant_id, installation_id, owner_login, owner_id, owner_type,
                    github_user_id, encrypted_refresh_token, created_at, updated_at
             FROM github_connections WHERE agent_key = ?",
        )
        .bind(b.key().to_string())
        .bind(a.key().to_string())
        .execute(store.pool())
        .await
        .unwrap();
        assert!(matches!(
            b.github_connection(&k).await,
            Err(StoreError::Crypto(CryptoError::Decrypt))
        ));
    }

    #[tokio::test]
    async fn repos_are_kept_across_disconnect_and_isolated_per_agent() {
        let (store, a) = test_util::agent("a").await;
        let ts = store.tenant(a.tenant_id());
        let b = ts.create_agent(test_util::definition("b")).await.unwrap();
        let b = ts.agent(b.key).await.unwrap();
        let k = key(1);
        a.save_github_connection(&k, &info(1, "acme"), &SecretString::new(TOKEN))
            .await
            .unwrap();
        assert_eq!(
            a.insert_agent_github_repo(11, "acme/report", RepoVisibility::Private)
                .await
                .unwrap(),
            GithubRepoInsert::Inserted
        );
        assert_eq!(
            a.insert_agent_github_repo(12, "acme/site", RepoVisibility::Public)
                .await
                .unwrap(),
            GithubRepoInsert::Inserted
        );
        assert_eq!(
            a.insert_agent_github_repo(11, "acme/report", RepoVisibility::Private)
                .await
                .unwrap(),
            GithubRepoInsert::AlreadyRecorded
        );
        let names: Vec<_> = a
            .agent_github_repos()
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.full_name)
            .collect();
        assert_eq!(names, ["acme/report", "acme/site"]);
        assert!(b.agent_github_repos().await.unwrap().is_empty());
        assert_eq!(b.agent_github_repo(11).await.unwrap(), None);
        assert_eq!(
            b.agent_github_repo_by_name("acme/report").await.unwrap(),
            None
        );
        assert!(!b.remove_agent_github_repo(11).await.unwrap());

        assert_eq!(
            a.agent_github_repo_by_name(" ACME/Report ")
                .await
                .unwrap()
                .unwrap()
                .repo_id,
            11
        );

        // Rename at GitHub, Pages URL.
        assert!(
            a.update_agent_github_repo(11, "acme/report-2026", RepoVisibility::Private)
                .await
                .unwrap()
        );
        assert!(
            a.set_agent_github_repo_pages(12, Some("https://acme.github.io/site/"))
                .await
                .unwrap()
        );
        let r = a.agent_github_repo(12).await.unwrap().unwrap();
        assert_eq!(r.pages_url.as_deref(), Some("https://acme.github.io/site/"));
        assert_eq!(
            a.agent_github_repo(11).await.unwrap().unwrap().full_name,
            "acme/report-2026"
        );

        assert!(a.delete_github_connection().await.unwrap());
        assert_eq!(a.agent_github_repos().await.unwrap().len(), 2);

        assert!(a.remove_agent_github_repo(11).await.unwrap());
        assert!(!a.remove_agent_github_repo(11).await.unwrap());
        assert_eq!(a.agent_github_repos().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn limit_is_enforced_even_for_concurrent_inserts() {
        let (_store, a) = test_util::agent("a").await;
        for i in 0..(MAX_AGENT_GITHUB_REPOS as i64 - 2) {
            a.insert_agent_github_repo(i, &format!("o/r{i}"), RepoVisibility::Private)
                .await
                .unwrap();
        }
        let mut handles = Vec::new();
        for i in 100..105_i64 {
            let a = a.clone();
            handles.push(tokio::spawn(async move {
                a.insert_agent_github_repo(i, &format!("o/c{i}"), RepoVisibility::Private)
                    .await
                    .unwrap()
            }));
        }
        let mut inserted = 0;
        for h in handles {
            if h.await.unwrap() == GithubRepoInsert::Inserted {
                inserted += 1;
            }
        }
        assert_eq!(inserted, 2);
        assert_eq!(
            a.agent_github_repos().await.unwrap().len(),
            MAX_AGENT_GITHUB_REPOS
        );
        assert_eq!(
            a.insert_agent_github_repo(999, "o/x", RepoVisibility::Public)
                .await
                .unwrap(),
            GithubRepoInsert::LimitReached
        );
    }

    #[tokio::test]
    async fn deleting_the_agent_cascades() {
        let (store, a) = test_util::agent("a").await;
        a.save_github_connection(&key(1), &info(1, "o"), &SecretString::new(TOKEN))
            .await
            .unwrap();
        a.insert_agent_github_repo(1, "o/r", RepoVisibility::Private)
            .await
            .unwrap();
        let ts = store.tenant(a.tenant_id());
        assert!(ts.delete_agent(a.key()).await.unwrap());
        let connections: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM github_connections")
            .fetch_one(store.pool())
            .await
            .unwrap();
        let repos: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_github_repos")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!((connections, repos), (0, 0));
    }
}
