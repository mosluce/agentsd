//! Google Calendar connector state, scoped by agent: the OAuth credential
//! (encrypted at rest) and the calendars the agent created.

use crate::agents::AgentStore;
use crate::crypto::{MasterKey, SecretString};
use crate::{Result, StoreError, now};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarCredential {
    pub refresh_token: SecretString,
}

/// Most calendars one agent may record (gcal-multi-calendar).
pub const MAX_AGENT_CALENDARS: usize = 20;

/// A calendar the agent created at Google and the platform recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentCalendar {
    pub calendar_id: String,
    pub summary: String,
    pub is_default: bool,
}

/// Outcome of [`AgentStore::insert_agent_calendar`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CalendarInsert {
    Inserted {
        is_default: bool,
    },
    /// The agent already records [`MAX_AGENT_CALENDARS`] calendars.
    LimitReached,
    /// Another recorded calendar has the same trimmed name.
    DuplicateName {
        calendar_id: String,
    },
}

/// Outcome of [`AgentStore::rename_agent_calendar`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CalendarRename {
    Renamed,
    NotFound,
    DuplicateName { calendar_id: String },
}

/// Associated data binding a ciphertext to its owning agent, so a blob copied
/// into another agent's row fails to decrypt.
fn aad(agent: &AgentStore) -> Vec<u8> {
    calendar_aad(&agent.tid, &agent.akey)
}

/// The associated data of a row from its raw ids (also used by
/// `encryption_check`).
pub(crate) fn calendar_aad(tenant_id: &str, agent_key: &str) -> Vec<u8> {
    format!("calendar_credentials:{tenant_id}:{agent_key}").into_bytes()
}

impl AgentStore {
    /// Saves (or replaces) the agent's Calendar credential. Only the
    /// encrypted refresh token is persisted.
    pub async fn save_calendar_credential(
        &self,
        master_key: &MasterKey,
        refresh_token: &SecretString,
    ) -> Result<()> {
        let encrypted = master_key.encrypt(refresh_token.expose().as_bytes(), &aad(self))?;
        let at = now();
        sqlx::query(
            "INSERT INTO calendar_credentials
                (tenant_id, agent_key, encrypted_refresh_token, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?)
             ON CONFLICT (agent_key) DO UPDATE SET
                encrypted_refresh_token = excluded.encrypted_refresh_token,
                updated_at = excluded.updated_at",
        )
        .bind(&self.tid)
        .bind(&self.akey)
        .bind(encrypted)
        .bind(at)
        .bind(at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Loads and decrypts the agent's Calendar credential. A wrong master key
    /// yields [`StoreError::Crypto`].
    pub async fn calendar_credential(
        &self,
        master_key: &MasterKey,
    ) -> Result<Option<CalendarCredential>> {
        let Some(blob) = sqlx::query_scalar::<_, Vec<u8>>(
            "SELECT encrypted_refresh_token
             FROM calendar_credentials WHERE tenant_id = ? AND agent_key = ?",
        )
        .bind(&self.tid)
        .bind(&self.akey)
        .fetch_optional(&self.pool)
        .await?
        else {
            return Ok(None);
        };
        let plaintext = master_key.decrypt(&blob, &aad(self))?;
        let token = String::from_utf8(plaintext)
            .map_err(|_| StoreError::Corrupt("refresh token is not UTF-8".into()))?;
        Ok(Some(CalendarCredential {
            refresh_token: SecretString::from(token),
        }))
    }

    /// Whether the agent has a stored Calendar credential (no decryption).
    pub async fn has_calendar_credential(&self) -> Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM calendar_credentials WHERE tenant_id = ? AND agent_key = ?)",
        )
        .bind(&self.tid)
        .bind(&self.akey)
        .fetch_one(&self.pool)
        .await?)
    }

    /// Deletes the agent's Calendar credential (the `agent_calendars` rows
    /// are kept). Returns whether one existed.
    pub async fn delete_calendar_credential(&self) -> Result<bool> {
        let done =
            sqlx::query("DELETE FROM calendar_credentials WHERE tenant_id = ? AND agent_key = ?")
                .bind(&self.tid)
                .bind(&self.akey)
                .execute(&self.pool)
                .await?;
        Ok(done.rows_affected() > 0)
    }

    /// The agent's recorded calendars, oldest first.
    pub async fn agent_calendars(&self) -> Result<Vec<AgentCalendar>> {
        list(&self.pool, &self.tid, &self.akey).await
    }

    /// One of the agent's recorded calendars.
    pub async fn agent_calendar(&self, calendar_id: &str) -> Result<Option<AgentCalendar>> {
        Ok(self
            .agent_calendars()
            .await?
            .into_iter()
            .find(|c| c.calendar_id == calendar_id))
    }

    /// The agent's default calendar, if it has any calendar.
    pub async fn default_calendar(&self) -> Result<Option<AgentCalendar>> {
        Ok(self
            .agent_calendars()
            .await?
            .into_iter()
            .find(|c| c.is_default))
    }

    /// Records a calendar the agent just created at Google. The first
    /// calendar becomes the default. Refuses past [`MAX_AGENT_CALENDARS`]
    /// and when another recorded calendar has the same (trimmed) name.
    /// Recording an already-recorded id only updates its name.
    pub async fn insert_agent_calendar(
        &self,
        calendar_id: &str,
        summary: &str,
    ) -> Result<CalendarInsert> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let existing = list(&mut *tx, &self.tid, &self.akey).await?;
        if let Some(c) = duplicate(&existing, summary, calendar_id) {
            return Ok(CalendarInsert::DuplicateName {
                calendar_id: c.calendar_id.clone(),
            });
        }
        let at = now();
        if let Some(c) = existing.iter().find(|c| c.calendar_id == calendar_id) {
            sqlx::query(
                "UPDATE agent_calendars SET summary = ?, updated_at = ?
                 WHERE tenant_id = ? AND agent_key = ? AND calendar_id = ?",
            )
            .bind(summary)
            .bind(at)
            .bind(&self.tid)
            .bind(&self.akey)
            .bind(calendar_id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(CalendarInsert::Inserted {
                is_default: c.is_default,
            });
        }
        if existing.len() >= MAX_AGENT_CALENDARS {
            return Ok(CalendarInsert::LimitReached);
        }
        let is_default = !existing.iter().any(|c| c.is_default);
        sqlx::query(
            "INSERT INTO agent_calendars
                (tenant_id, agent_key, calendar_id, summary, is_default, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&self.tid)
        .bind(&self.akey)
        .bind(calendar_id)
        .bind(summary)
        .bind(is_default)
        .bind(at)
        .bind(at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(CalendarInsert::Inserted { is_default })
    }

    /// Records a new name for one of the agent's calendars (the caller
    /// renames it at Google). Refuses a name another recorded calendar has.
    pub async fn rename_agent_calendar(
        &self,
        calendar_id: &str,
        summary: &str,
    ) -> Result<CalendarRename> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let existing = list(&mut *tx, &self.tid, &self.akey).await?;
        if !existing.iter().any(|c| c.calendar_id == calendar_id) {
            return Ok(CalendarRename::NotFound);
        }
        if let Some(c) = duplicate(&existing, summary, calendar_id) {
            return Ok(CalendarRename::DuplicateName {
                calendar_id: c.calendar_id.clone(),
            });
        }
        sqlx::query(
            "UPDATE agent_calendars SET summary = ?, updated_at = ?
             WHERE tenant_id = ? AND agent_key = ? AND calendar_id = ?",
        )
        .bind(summary)
        .bind(now())
        .bind(&self.tid)
        .bind(&self.akey)
        .bind(calendar_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(CalendarRename::Renamed)
    }

    /// Makes one of the agent's calendars its default. Returns whether the
    /// calendar is recorded for this agent.
    pub async fn set_default_calendar(&self, calendar_id: &str) -> Result<bool> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let existing = list(&mut *tx, &self.tid, &self.akey).await?;
        if !existing.iter().any(|c| c.calendar_id == calendar_id) {
            return Ok(false);
        }
        sqlx::query(
            "UPDATE agent_calendars SET is_default = 0
             WHERE tenant_id = ? AND agent_key = ? AND is_default = 1",
        )
        .bind(&self.tid)
        .bind(&self.akey)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE agent_calendars SET is_default = 1, updated_at = ?
             WHERE tenant_id = ? AND agent_key = ? AND calendar_id = ?",
        )
        .bind(now())
        .bind(&self.tid)
        .bind(&self.akey)
        .bind(calendar_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Forgets one of the agent's calendars (the calendar itself stays at
    /// Google). When it was the default, the oldest remaining calendar
    /// becomes the default. Returns whether it was recorded.
    pub async fn remove_agent_calendar(&self, calendar_id: &str) -> Result<bool> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let existing = list(&mut *tx, &self.tid, &self.akey).await?;
        let Some(gone) = existing.iter().find(|c| c.calendar_id == calendar_id) else {
            return Ok(false);
        };
        sqlx::query(
            "DELETE FROM agent_calendars
             WHERE tenant_id = ? AND agent_key = ? AND calendar_id = ?",
        )
        .bind(&self.tid)
        .bind(&self.akey)
        .bind(calendar_id)
        .execute(&mut *tx)
        .await?;
        if gone.is_default
            && let Some(next) = existing.iter().find(|c| c.calendar_id != calendar_id)
        {
            sqlx::query(
                "UPDATE agent_calendars SET is_default = 1, updated_at = ?
                 WHERE tenant_id = ? AND agent_key = ? AND calendar_id = ?",
            )
            .bind(now())
            .bind(&self.tid)
            .bind(&self.akey)
            .bind(&next.calendar_id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(true)
    }
}

/// The recorded calendar other than `except` whose trimmed name equals the
/// trimmed `summary`.
fn duplicate<'a>(
    existing: &'a [AgentCalendar],
    summary: &str,
    except: &str,
) -> Option<&'a AgentCalendar> {
    let want = summary.trim();
    existing
        .iter()
        .find(|c| c.calendar_id != except && c.summary.trim() == want)
}

/// The agent's calendars, oldest first.
async fn list<'e, E>(executor: E, tid: &str, akey: &str) -> Result<Vec<AgentCalendar>>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let rows: Vec<(String, String, bool)> = sqlx::query_as(
        "SELECT calendar_id, summary, is_default FROM agent_calendars
         WHERE tenant_id = ? AND agent_key = ?
         ORDER BY created_at, rowid",
    )
    .bind(tid)
    .bind(akey)
    .fetch_all(executor)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(calendar_id, summary, is_default)| AgentCalendar {
            calendar_id,
            summary,
            is_default,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;

    use super::*;
    use crate::crypto::CryptoError;
    use crate::test_util;

    const TOKEN: &str = "1//0g-calendar-secret-refresh-token";

    fn key(byte: u8) -> MasterKey {
        MasterKey::from_base64(&STANDARD.encode([byte; 32])).unwrap()
    }

    #[tokio::test]
    async fn credential_round_trip_and_ciphertext_only() {
        let (store, a) = test_util::agent("a").await;
        let k = key(1);
        assert_eq!(a.calendar_credential(&k).await.unwrap(), None);
        assert!(!a.has_calendar_credential().await.unwrap());

        a.save_calendar_credential(&k, &SecretString::new(TOKEN))
            .await
            .unwrap();
        assert!(a.has_calendar_credential().await.unwrap());
        let cred = a.calendar_credential(&k).await.unwrap().unwrap();
        assert_eq!(cred.refresh_token.expose(), TOKEN);

        let blob: Vec<u8> =
            sqlx::query_scalar("SELECT encrypted_refresh_token FROM calendar_credentials")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert!(!blob.windows(TOKEN.len()).any(|w| w == TOKEN.as_bytes()));
        assert_eq!(blob.len(), 12 + TOKEN.len() + 16);

        a.save_calendar_credential(&k, &SecretString::new("new"))
            .await
            .unwrap();
        let cred = a.calendar_credential(&k).await.unwrap().unwrap();
        assert_eq!(cred.refresh_token.expose(), "new");
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM calendar_credentials")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(n, 1);

        assert!(a.delete_calendar_credential().await.unwrap());
        assert!(!a.delete_calendar_credential().await.unwrap());
        assert_eq!(a.calendar_credential(&k).await.unwrap(), None);
    }

    #[tokio::test]
    async fn wrong_key_is_an_error() {
        let (_store, a) = test_util::agent("a").await;
        a.save_calendar_credential(&key(1), &SecretString::new(TOKEN))
            .await
            .unwrap();
        assert!(matches!(
            a.calendar_credential(&key(2)).await,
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
        a.save_calendar_credential(&k, &SecretString::new(TOKEN))
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO calendar_credentials
             SELECT ?, tenant_id, encrypted_refresh_token, created_at, updated_at
             FROM calendar_credentials WHERE agent_key = ?",
        )
        .bind(b.key().to_string())
        .bind(a.key().to_string())
        .execute(store.pool())
        .await
        .unwrap();
        assert!(matches!(
            b.calendar_credential(&k).await,
            Err(StoreError::Crypto(CryptoError::Decrypt))
        ));
    }

    fn inserted(is_default: bool) -> CalendarInsert {
        CalendarInsert::Inserted { is_default }
    }

    #[tokio::test]
    async fn first_calendar_is_default_and_disconnect_keeps_them() {
        let (_store, a) = test_util::agent("a").await;
        let k = key(1);
        assert!(a.agent_calendars().await.unwrap().is_empty());
        assert_eq!(a.default_calendar().await.unwrap(), None);
        a.save_calendar_credential(&k, &SecretString::new(TOKEN))
            .await
            .unwrap();
        let r = a.insert_agent_calendar("cal1@group", "行程").await.unwrap();
        assert_eq!(r, inserted(true));
        let r = a
            .insert_agent_calendar("cal2@group", "專案 X")
            .await
            .unwrap();
        assert_eq!(r, inserted(false));
        let cals = a.agent_calendars().await.unwrap();
        let ids: Vec<_> = cals.iter().map(|c| c.calendar_id.as_str()).collect();
        assert_eq!(ids, ["cal1@group", "cal2@group"]);
        assert_eq!(
            a.default_calendar().await.unwrap().unwrap().calendar_id,
            "cal1@group"
        );
        assert_eq!(
            a.agent_calendar("cal2@group")
                .await
                .unwrap()
                .unwrap()
                .summary,
            "專案 X"
        );
        assert_eq!(a.agent_calendar("nope").await.unwrap(), None);

        assert!(a.delete_calendar_credential().await.unwrap());
        assert_eq!(a.agent_calendars().await.unwrap(), cals);
    }

    #[tokio::test]
    async fn re_recording_an_id_only_updates_its_name() {
        let (_store, a) = test_util::agent("a").await;
        a.insert_agent_calendar("c1", "A").await.unwrap();
        a.insert_agent_calendar("c2", "B").await.unwrap();
        assert_eq!(
            a.insert_agent_calendar("c2", "B2").await.unwrap(),
            inserted(false)
        );
        let cals = a.agent_calendars().await.unwrap();
        assert_eq!(cals.len(), 2);
        assert_eq!(cals[1].summary, "B2");
    }

    #[tokio::test]
    async fn limit_and_duplicate_names() {
        let (_store, a) = test_util::agent("a").await;
        for i in 0..MAX_AGENT_CALENDARS {
            let r = a
                .insert_agent_calendar(&format!("c{i}"), &format!("cal {i}"))
                .await
                .unwrap();
            assert_eq!(r, inserted(i == 0));
        }
        assert_eq!(
            a.insert_agent_calendar("extra", "extra").await.unwrap(),
            CalendarInsert::LimitReached
        );
        assert_eq!(
            a.insert_agent_calendar("dup", "  cal 3  ").await.unwrap(),
            CalendarInsert::DuplicateName {
                calendar_id: "c3".into()
            }
        );
        assert_eq!(
            a.agent_calendars().await.unwrap().len(),
            MAX_AGENT_CALENDARS
        );
    }

    #[tokio::test]
    async fn rename_checks_ownership_and_duplicates() {
        let (_store, a) = test_util::agent("a").await;
        a.insert_agent_calendar("c1", "行程").await.unwrap();
        a.insert_agent_calendar("c2", "專案 X").await.unwrap();
        assert_eq!(
            a.rename_agent_calendar("c2", "行程 ").await.unwrap(),
            CalendarRename::DuplicateName {
                calendar_id: "c1".into()
            }
        );
        assert_eq!(
            a.rename_agent_calendar("nope", "x").await.unwrap(),
            CalendarRename::NotFound
        );
        // Renaming to its own name is fine.
        assert_eq!(
            a.rename_agent_calendar("c2", "專案 X").await.unwrap(),
            CalendarRename::Renamed
        );
        assert_eq!(
            a.rename_agent_calendar("c2", "專案 X（結案）")
                .await
                .unwrap(),
            CalendarRename::Renamed
        );
        assert_eq!(
            a.agent_calendar("c2").await.unwrap().unwrap().summary,
            "專案 X（結案）"
        );
    }

    #[tokio::test]
    async fn set_default_moves_the_flag() {
        let (_store, a) = test_util::agent("a").await;
        a.insert_agent_calendar("c1", "行程").await.unwrap();
        a.insert_agent_calendar("c2", "專案 X").await.unwrap();
        assert!(a.set_default_calendar("c2").await.unwrap());
        assert!(!a.set_default_calendar("nope").await.unwrap());
        let cals = a.agent_calendars().await.unwrap();
        assert!(!cals[0].is_default);
        assert!(cals[1].is_default);
    }

    #[tokio::test]
    async fn removing_the_default_promotes_the_oldest_remaining() {
        let (_store, a) = test_util::agent("a").await;
        a.insert_agent_calendar("c1", "行程").await.unwrap();
        a.insert_agent_calendar("c2", "專案 X").await.unwrap();
        a.insert_agent_calendar("c3", "專案 Y").await.unwrap();
        assert!(a.remove_agent_calendar("c1").await.unwrap());
        assert!(!a.remove_agent_calendar("c1").await.unwrap());
        assert_eq!(
            a.default_calendar().await.unwrap().unwrap().calendar_id,
            "c2"
        );
        // Removing a non-default keeps the default.
        assert!(a.remove_agent_calendar("c3").await.unwrap());
        assert_eq!(
            a.default_calendar().await.unwrap().unwrap().calendar_id,
            "c2"
        );
        assert!(a.remove_agent_calendar("c2").await.unwrap());
        assert_eq!(a.default_calendar().await.unwrap(), None);
        // The next calendar becomes the default again.
        assert_eq!(
            a.insert_agent_calendar("c4", "新").await.unwrap(),
            inserted(true)
        );
    }

    #[tokio::test]
    async fn one_default_per_agent_is_enforced_by_the_schema() {
        let (store, a) = test_util::agent("a").await;
        a.insert_agent_calendar("c1", "A").await.unwrap();
        a.insert_agent_calendar("c2", "B").await.unwrap();
        let r = sqlx::query("UPDATE agent_calendars SET is_default = 1 WHERE calendar_id = 'c2'")
            .execute(store.pool())
            .await;
        assert!(r.is_err());
    }

    #[tokio::test]
    async fn agents_may_share_names_and_are_isolated() {
        let (store, a) = test_util::agent("a").await;
        let ts = store.tenant(a.tenant_id());
        let b = ts.create_agent(test_util::definition("b")).await.unwrap();
        let b = ts.agent(b.key).await.unwrap();
        a.insert_agent_calendar("ca", "行程").await.unwrap();
        assert_eq!(
            b.insert_agent_calendar("cb", "行程").await.unwrap(),
            inserted(true)
        );
        assert_eq!(b.agent_calendar("ca").await.unwrap(), None);
        assert!(!b.set_default_calendar("ca").await.unwrap());
        assert!(!b.remove_agent_calendar("ca").await.unwrap());
        assert_eq!(
            b.rename_agent_calendar("ca", "x").await.unwrap(),
            CalendarRename::NotFound
        );
        assert_eq!(
            a.agent_calendar("ca").await.unwrap().unwrap().summary,
            "行程"
        );
    }

    #[tokio::test]
    async fn deleting_agent_cascades_both_tables() {
        let (store, a) = test_util::agent("a").await;
        a.save_calendar_credential(&key(1), &SecretString::new(TOKEN))
            .await
            .unwrap();
        a.insert_agent_calendar("c", "s").await.unwrap();
        a.insert_agent_calendar("c2", "s2").await.unwrap();
        sqlx::query("DELETE FROM agents WHERE agent_key = ?")
            .bind(a.key().to_string())
            .execute(store.pool())
            .await
            .unwrap();
        for table in ["calendar_credentials", "agent_calendars"] {
            let n: i64 =
                sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
                    .fetch_one(store.pool())
                    .await
                    .unwrap();
            assert_eq!(n, 0, "{table}");
        }
    }

    #[tokio::test]
    async fn tenants_are_isolated() {
        let (store, a) = test_util::agent("a").await;
        let other = store
            .operator()
            .create_tenant("t2", "owner2")
            .await
            .unwrap();
        let ots = store.tenant(other.id);
        let b = ots.create_agent(test_util::definition("a")).await.unwrap();
        let b = ots.agent(b.key).await.unwrap();
        let k = key(1);
        a.save_calendar_credential(&k, &SecretString::new(TOKEN))
            .await
            .unwrap();
        a.insert_agent_calendar("c", "s").await.unwrap();
        assert!(!b.has_calendar_credential().await.unwrap());
        assert_eq!(b.calendar_credential(&k).await.unwrap(), None);
        assert!(b.agent_calendars().await.unwrap().is_empty());
        assert_eq!(b.agent_calendar("c").await.unwrap(), None);
        assert!(!b.remove_agent_calendar("c").await.unwrap());
    }
}
