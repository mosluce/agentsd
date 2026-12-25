//! [`OperatorAccessStore`]: the platform operator role of persons
//! (console-operator-tools D1/D2, platform-operators spec).
//!
//! The role belongs to a person, not to a tenant, and is granted and
//! revoked only by the operator CLI. The console asks [`is_operator`] on
//! every operator-area request (together with the session and 2FA checks),
//! so revoking takes effect at once.
//!
//! [`is_operator`]: OperatorAccessStore::is_operator

use chrono::{DateTime, Utc};
use sqlx::sqlite::SqlitePool;

use crate::{PersonId, Result, begin_write, ts};

/// A person holding the operator role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformOperator {
    pub person_id: PersonId,
    pub granted_at: DateTime<Utc>,
}

/// Outcome of [`OperatorAccessStore::grant`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantOutcome {
    Granted,
    AlreadyOperator,
    /// The person has no 2FA turned on (required, console-operator-tools D3).
    MfaRequired,
}

/// Platform operators. Obtained from [`crate::Store::operators`].
#[derive(Debug, Clone)]
pub struct OperatorAccessStore {
    pool: SqlitePool,
}

impl OperatorAccessStore {
    pub(crate) fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    /// Whether the person holds the operator role.
    pub async fn is_operator(&self, person: &PersonId) -> Result<bool> {
        let row: Option<i64> =
            sqlx::query_scalar("SELECT 1 FROM platform_operators WHERE person_id = ?")
                .bind(person.as_str())
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.is_some())
    }

    /// The operator row of the person, if any.
    pub async fn operator(&self, person: &PersonId) -> Result<Option<PlatformOperator>> {
        let at: Option<DateTime<Utc>> =
            sqlx::query_scalar("SELECT granted_at FROM platform_operators WHERE person_id = ?")
                .bind(person.as_str())
                .fetch_optional(&self.pool)
                .await?;
        Ok(at.map(|granted_at| PlatformOperator {
            person_id: person.clone(),
            granted_at,
        }))
    }

    /// Grants the role to a person with 2FA on. Checking 2FA and inserting
    /// happen in one transaction, so a concurrent 2FA disable cannot slip
    /// between them.
    pub async fn grant(&self, person: &PersonId, at: DateTime<Utc>) -> Result<GrantOutcome> {
        let mut tx = begin_write(&self.pool).await?;
        let mfa: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM person_totp WHERE person_id = ? AND enabled_at IS NOT NULL",
        )
        .bind(person.as_str())
        .fetch_optional(&mut *tx)
        .await?;
        if mfa.is_none() {
            return Ok(GrantOutcome::MfaRequired);
        }
        let inserted = sqlx::query(
            "INSERT INTO platform_operators (person_id, granted_at) VALUES (?, ?)
             ON CONFLICT (person_id) DO NOTHING",
        )
        .bind(person.as_str())
        .bind(ts(at))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(if inserted == 1 {
            GrantOutcome::Granted
        } else {
            GrantOutcome::AlreadyOperator
        })
    }

    /// Revokes the role. Returns whether the person held it.
    pub async fn revoke(&self, person: &PersonId) -> Result<bool> {
        Ok(
            sqlx::query("DELETE FROM platform_operators WHERE person_id = ?")
                .bind(person.as_str())
                .execute(&self.pool)
                .await?
                .rows_affected()
                > 0,
        )
    }

    /// Every operator, oldest grant first.
    pub async fn list(&self) -> Result<Vec<PlatformOperator>> {
        let rows: Vec<(String, DateTime<Utc>)> = sqlx::query_as(
            "SELECT person_id, granted_at FROM platform_operators ORDER BY granted_at, person_id",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(p, granted_at)| PlatformOperator {
                person_id: PersonId::from_stored(p),
                granted_at,
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;
    use crate::{ConfirmSetup, MasterKey, Store};

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 22, 9, 0, 0).unwrap()
    }

    async fn with_mfa(store: &Store, person: &PersonId) {
        let key = MasterKey::from_bytes(&[3u8; 32]).unwrap();
        let secret = store.mfa().start_setup(&key, person, t0()).await.unwrap();
        let code = crate::mfa::totp::code_at(&secret, crate::mfa::totp::step_of(t0())).unwrap();
        let out = store
            .mfa()
            .confirm_setup(&key, person, &code, None, t0())
            .await
            .unwrap();
        assert!(matches!(out, ConfirmSetup::Enabled { .. }));
    }

    #[tokio::test]
    async fn grant_needs_mfa_and_is_idempotent() {
        let store = Store::open_in_memory().await.unwrap();
        let ops = store.operators();
        let p = PersonId::from_stored("p_ops");
        assert_eq!(
            ops.grant(&p, t0()).await.unwrap(),
            GrantOutcome::MfaRequired
        );
        assert!(!ops.is_operator(&p).await.unwrap());
        with_mfa(&store, &p).await;
        assert_eq!(ops.grant(&p, t0()).await.unwrap(), GrantOutcome::Granted);
        assert_eq!(
            ops.grant(&p, t0()).await.unwrap(),
            GrantOutcome::AlreadyOperator
        );
        assert!(ops.is_operator(&p).await.unwrap());
        assert_eq!(
            ops.operator(&p).await.unwrap(),
            Some(PlatformOperator {
                person_id: p.clone(),
                granted_at: t0()
            })
        );
        assert_eq!(ops.list().await.unwrap().len(), 1);
        assert!(ops.revoke(&p).await.unwrap());
        assert!(!ops.revoke(&p).await.unwrap());
        assert!(!ops.is_operator(&p).await.unwrap());
        assert!(ops.list().await.unwrap().is_empty());
    }
}
