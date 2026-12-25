//! [`ConsoleStore`]: web console sign-in state (multi-tenancy design D7) —
//! sessions, pending OAuth logins, the display names of signed-in users and
//! the invite-code lockout. None of it is tenant data; tenant data is read
//! through [`crate::TenantStore`] after the console has checked membership.
//!
//! Secrets never reach the database in plain text: sessions and OAuth states
//! are keyed by the SHA-256 of their random values, computed by the caller.
//! Every time-dependent operation takes the current time explicitly so the
//! console can inject its clock.

use chrono::{DateTime, Duration, Utc};
use sqlx::sqlite::SqlitePool;

use crate::{IdentityKind, Result, TenantStore, ts};

/// Consecutive failed invite redemptions that trigger a lockout.
pub const INVITE_MAX_FAILURES: i64 = 5;
/// How long a lockout lasts.
pub const INVITE_LOCKOUT: Duration = Duration::minutes(15);

/// A stored console session (looked up by the hash of its id).
#[derive(Clone, PartialEq, Eq)]
pub struct WebSession {
    /// The signed-in person (a stored person id, see [`crate::PersonId`]).
    pub user_id: String,
    /// Per-session CSRF token. Never logged.
    pub csrf_token: String,
    pub created_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
    /// Absolute expiry.
    pub expires_at: DateTime<Utc>,
}

impl std::fmt::Debug for WebSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebSession")
            .field("user_id", &self.user_id)
            .field("csrf_token", &"<redacted>")
            .field("created_at", &self.created_at)
            .field("last_seen_at", &self.last_seen_at)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// What a pending OAuth flow is for (console-line-login).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OAuthIntent {
    /// Sign in (find or create the identity's person).
    Login,
    /// Bind the identity to the signed-in person.
    Bind,
    /// Install the platform shared bot into a guild (shared-discord-bot).
    Install,
}

impl OAuthIntent {
    pub fn as_str(self) -> &'static str {
        match self {
            OAuthIntent::Login => "login",
            OAuthIntent::Bind => "bind",
            OAuthIntent::Install => "install",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "login" => Some(OAuthIntent::Login),
            "bind" => Some(OAuthIntent::Bind),
            "install" => Some(OAuthIntent::Install),
            _ => None,
        }
    }
}

/// A pending OAuth flow's purpose and its extra bindings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthFlow {
    pub provider: IdentityKind,
    pub intent: OAuthIntent,
    /// SHA-256 of the OpenID Connect nonce (LINE).
    pub nonce_hash: Option<Vec<u8>>,
    /// SHA-256 of the session id a `Bind` flow belongs to.
    pub session_hash: Option<Vec<u8>>,
}

/// A consumed OAuth flow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingOAuth {
    /// Hash of the cookie the flow was bound to.
    pub binding_hash: Vec<u8>,
    pub expires_at: DateTime<Utc>,
    pub flow: OAuthFlow,
}

/// Outcome of a failed invite redemption.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InviteFailure {
    /// Still allowed to try; `remaining` attempts before a lockout.
    Counted { remaining: i64 },
    /// This failure started a lockout until the given time.
    LockedUntil(DateTime<Utc>),
}

/// Console sign-in state. Obtained from [`crate::Store::console`].
#[derive(Debug, Clone)]
pub struct ConsoleStore {
    pool: SqlitePool,
}

impl ConsoleStore {
    pub(crate) fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    // ----- sessions ----------------------------------------------------

    /// Stores a new session. `id_hash` is the SHA-256 of the cookie value.
    pub async fn create_session(
        &self,
        id_hash: &[u8],
        user_id: &str,
        csrf_token: &str,
        at: DateTime<Utc>,
        expires_at: DateTime<Utc>,
    ) -> Result<()> {
        let at = ts(at);
        sqlx::query(
            "INSERT INTO web_sessions (id_hash, user_id, csrf_token, created_at, last_seen_at, expires_at)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(id_hash)
        .bind(user_id)
        .bind(csrf_token)
        .bind(at)
        .bind(at)
        .bind(ts(expires_at))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The session with this id hash, regardless of expiry (the caller
    /// decides, see the console's session layer).
    pub async fn session(&self, id_hash: &[u8]) -> Result<Option<WebSession>> {
        type Row = (String, String, DateTime<Utc>, DateTime<Utc>, DateTime<Utc>);
        let row: Option<Row> = sqlx::query_as(
            "SELECT user_id, csrf_token, created_at, last_seen_at, expires_at
                 FROM web_sessions WHERE id_hash = ?",
        )
        .bind(id_hash)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(
            |(user_id, csrf_token, created_at, last_seen_at, expires_at)| WebSession {
                user_id,
                csrf_token,
                created_at,
                last_seen_at,
                expires_at,
            },
        ))
    }

    /// Records activity (resets the idle timer).
    pub async fn touch_session(&self, id_hash: &[u8], at: DateTime<Utc>) -> Result<()> {
        sqlx::query("UPDATE web_sessions SET last_seen_at = ? WHERE id_hash = ?")
            .bind(ts(at))
            .bind(id_hash)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Deletes every console session (and 2FA challenge) of test accounts
    /// (staging-e2e-session D3). Returns how many sessions were deleted.
    pub async fn delete_test_sessions(&self) -> Result<u64> {
        let pattern = format!("{}%", crate::TEST_PERSON_PREFIX.replace('_', "\\_"));
        let mut tx = crate::begin_write(&self.pool).await?;
        let done = sqlx::query("DELETE FROM web_sessions WHERE user_id LIKE ? ESCAPE '\\'")
            .bind(&pattern)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM mfa_challenges WHERE person_id LIKE ? ESCAPE '\\'")
            .bind(&pattern)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(done.rows_affected())
    }

    /// Deletes a session (logout, expiry). Returns whether it existed.
    pub async fn delete_session(&self, id_hash: &[u8]) -> Result<bool> {
        let done = sqlx::query("DELETE FROM web_sessions WHERE id_hash = ?")
            .bind(id_hash)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Deletes sessions past their absolute expiry or idle for `idle`.
    pub async fn purge_sessions(&self, at: DateTime<Utc>, idle: Duration) -> Result<u64> {
        let at = ts(at);
        let done =
            sqlx::query("DELETE FROM web_sessions WHERE expires_at <= ? OR last_seen_at <= ?")
                .bind(at)
                .bind(ts(at - idle))
                .execute(&self.pool)
                .await?;
        Ok(done.rows_affected())
    }

    /// Replaces the session's pending flash message.
    pub async fn set_flash(&self, id_hash: &[u8], flash: Option<&str>) -> Result<()> {
        sqlx::query("UPDATE web_sessions SET flash = ? WHERE id_hash = ?")
            .bind(flash)
            .bind(id_hash)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Takes (reads and clears) the session's pending flash message.
    pub async fn take_flash(&self, id_hash: &[u8]) -> Result<Option<String>> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let flash: Option<Option<String>> =
            sqlx::query_scalar("SELECT flash FROM web_sessions WHERE id_hash = ?")
                .bind(id_hash)
                .fetch_optional(&mut *tx)
                .await?;
        let flash = flash.flatten();
        if flash.is_some() {
            sqlx::query("UPDATE web_sessions SET flash = NULL WHERE id_hash = ?")
                .bind(id_hash)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(flash)
    }

    // ----- OAuth states ------------------------------------------------

    /// Stores a pending OAuth flow: the hash of the single-use `state`, the
    /// hash of the cookie it is bound to (pre-session or session) and what
    /// the flow is for.
    pub async fn create_oauth_state(
        &self,
        state_hash: &[u8],
        binding_hash: &[u8],
        flow: &OAuthFlow,
        at: DateTime<Utc>,
        expires_at: DateTime<Utc>,
    ) -> Result<()> {
        let at = ts(at);
        // Opportunistic cleanup of abandoned logins.
        sqlx::query("DELETE FROM oauth_states WHERE expires_at <= ?")
            .bind(at)
            .execute(&self.pool)
            .await?;
        sqlx::query(
            "INSERT INTO oauth_states (state_hash, binding_hash, created_at, expires_at,
                 provider, intent, nonce_hash, session_hash)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(state_hash)
        .bind(binding_hash)
        .bind(at)
        .bind(ts(expires_at))
        .bind(flow.provider.as_str())
        .bind(flow.intent.as_str())
        .bind(flow.nonce_hash.as_deref())
        .bind(flow.session_hash.as_deref())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Consumes a pending OAuth flow: deletes it and returns it. A second
    /// call with the same state returns `None`.
    pub async fn consume_oauth_state(&self, state_hash: &[u8]) -> Result<Option<PendingOAuth>> {
        type Row = (
            Vec<u8>,
            DateTime<Utc>,
            String,
            String,
            Option<Vec<u8>>,
            Option<Vec<u8>>,
        );
        let row: Option<Row> = sqlx::query_as(
            "DELETE FROM oauth_states WHERE state_hash = ?
             RETURNING binding_hash, expires_at, provider, intent, nonce_hash, session_hash",
        )
        .bind(state_hash)
        .fetch_optional(&self.pool)
        .await?;
        row.map(
            |(binding_hash, expires_at, provider, intent, nonce_hash, session_hash)| {
                Ok(PendingOAuth {
                    binding_hash,
                    expires_at,
                    flow: OAuthFlow {
                        provider: IdentityKind::parse(&provider).ok_or_else(|| {
                            crate::StoreError::Corrupt(format!("oauth provider {provider:?}"))
                        })?,
                        intent: OAuthIntent::parse(&intent).ok_or_else(|| {
                            crate::StoreError::Corrupt(format!("oauth intent {intent:?}"))
                        })?,
                        nonce_hash,
                        session_hash,
                    },
                })
            },
        )
        .transpose()
    }

    // ----- invite lockout ----------------------------------------------

    /// When the user is locked out of invite redemption, until when.
    pub async fn invite_locked_until(
        &self,
        user_id: &str,
        at: DateTime<Utc>,
    ) -> Result<Option<DateTime<Utc>>> {
        let until: Option<Option<DateTime<Utc>>> =
            sqlx::query_scalar("SELECT locked_until FROM invite_attempts WHERE user_id = ?")
                .bind(user_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(until.flatten().filter(|u| *u > ts(at)))
    }

    /// Counts a failed redemption; the fifth consecutive failure locks the
    /// user out for [`INVITE_LOCKOUT`] and resets the counter.
    pub async fn record_invite_failure(
        &self,
        user_id: &str,
        at: DateTime<Utc>,
    ) -> Result<InviteFailure> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let failures: i64 = sqlx::query_scalar(
            "INSERT INTO invite_attempts (user_id, failures) VALUES (?, 1)
             ON CONFLICT (user_id) DO UPDATE SET failures = failures + 1
             RETURNING failures",
        )
        .bind(user_id)
        .fetch_one(&mut *tx)
        .await?;
        let outcome = if failures >= INVITE_MAX_FAILURES {
            let until = ts(at + INVITE_LOCKOUT);
            sqlx::query(
                "UPDATE invite_attempts SET failures = 0, locked_until = ? WHERE user_id = ?",
            )
            .bind(until)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
            InviteFailure::LockedUntil(until)
        } else {
            InviteFailure::Counted {
                remaining: INVITE_MAX_FAILURES - failures,
            }
        };
        tx.commit().await?;
        Ok(outcome)
    }

    /// Resets the failure counter after a successful redemption.
    pub async fn clear_invite_failures(&self, user_id: &str) -> Result<()> {
        sqlx::query("DELETE FROM invite_attempts WHERE user_id = ?")
            .bind(user_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

impl TenantStore {
    /// Renames the tenant (console settings, owner only). Returns false if
    /// the tenant does not exist. The name must be 1-100 characters after
    /// trimming (the console applies its own, stricter limit).
    pub async fn rename(&self, name: &str) -> Result<bool> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 100 {
            return Err(crate::StoreError::InvalidArgument(
                "tenant name must be 1-100 characters".into(),
            ));
        }
        let done = sqlx::query("UPDATE tenants SET name = ?, updated_at = ? WHERE id = ?")
            .bind(name)
            .bind(crate::now())
            .bind(&self.tid)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Sets or clears (`None`) the workspace time zone (console settings,
    /// owners and admins; workspace-timezone D1, timezone-admin-editable). Returns false if the tenant does
    /// not exist. The value must be an IANA time zone name.
    pub async fn set_timezone(&self, timezone: Option<&str>) -> Result<bool> {
        if let Some(tz) = timezone
            && tz.parse::<chrono_tz::Tz>().is_err()
        {
            return Err(crate::StoreError::InvalidArgument(format!(
                "unknown time zone `{tz}`; use an IANA name such as `Asia/Taipei`"
            )));
        }
        let done = sqlx::query("UPDATE tenants SET timezone = ?, updated_at = ? WHERE id = ?")
            .bind(timezone)
            .bind(crate::now())
            .bind(&self.tid)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Number of channel bindings of all agents of the tenant.
    pub async fn count_channel_bindings(&self) -> Result<u64> {
        let n: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM channel_bindings WHERE tenant_id = ?")
                .bind(&self.tid)
                .fetch_one(&self.pool)
                .await?;
        Ok(u64::try_from(n).unwrap_or(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;

    fn t(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    #[tokio::test]
    async fn test_sessions_are_deleted_and_others_kept() {
        let store = Store::open_in_memory().await.unwrap();
        let c = store.console();
        let at = t("2026-11-23T00:00:00Z");
        let until = t("2026-11-23T01:00:00Z");
        c.create_session(b"real", "310000000000000001", "c1", at, until)
            .await
            .unwrap();
        c.create_session(b"p", "p_abc", "c2", at, until)
            .await
            .unwrap();
        c.create_session(b"t1", "t_e2e_owner", "c3", at, until)
            .await
            .unwrap();
        c.create_session(b"t2", "t_e2e_admin", "c4", at, until)
            .await
            .unwrap();
        // `_` is a LIKE wildcard: an id like `tx…` must not match.
        c.create_session(b"tx", "txyz", "c5", at, until)
            .await
            .unwrap();
        assert_eq!(c.delete_test_sessions().await.unwrap(), 2);
        for kept in [&b"real"[..], b"p", b"tx"] {
            assert!(c.session(kept).await.unwrap().is_some());
        }
        assert!(c.session(b"t1").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_persons_have_no_identity() {
        let store = Store::open_in_memory().await.unwrap();
        let a = store.accounts();
        let id = crate::PersonId::from_stored("t_e2e_owner");
        let p = a.ensure_test_person(&id, "E2E owner").await.unwrap();
        assert_eq!(p.display_name, "E2E owner");
        a.ensure_test_person(&id, "again").await.unwrap();
        assert!(a.identities_of(&id).await.unwrap().is_empty());
        let real = crate::PersonId::from_stored("310000000000000001");
        assert!(matches!(
            a.ensure_test_person(&real, "x").await,
            Err(crate::StoreError::InvalidArgument(_))
        ));
        assert!(a.person(&real).await.unwrap().is_none());
        a.record_test_sign_in(&id, t("2026-11-23T00:00:00Z"))
            .await
            .unwrap();
        assert!(
            a.person(&id)
                .await
                .unwrap()
                .unwrap()
                .last_login_at
                .is_some()
        );
    }

    #[tokio::test]
    async fn session_round_trip_touch_and_delete() {
        let store = Store::open_in_memory().await.unwrap();
        let c = store.console();
        let at = t("2026-11-01T00:00:00Z");
        c.create_session(b"h1", "u1", "csrf", at, at + Duration::days(7))
            .await
            .unwrap();
        let s = c.session(b"h1").await.unwrap().unwrap();
        assert_eq!(s.user_id, "u1");
        assert_eq!(s.last_seen_at, at);
        assert!(!format!("{s:?}").contains("csrf\""));
        c.touch_session(b"h1", at + Duration::hours(1))
            .await
            .unwrap();
        assert_eq!(
            c.session(b"h1").await.unwrap().unwrap().last_seen_at,
            at + Duration::hours(1)
        );
        assert!(c.delete_session(b"h1").await.unwrap());
        assert!(c.session(b"h1").await.unwrap().is_none());
        assert!(!c.delete_session(b"h1").await.unwrap());
    }

    #[tokio::test]
    async fn flash_is_taken_once() {
        let store = Store::open_in_memory().await.unwrap();
        let c = store.console();
        let at = t("2026-11-01T00:00:00Z");
        c.create_session(b"h", "u", "x", at, at + Duration::days(7))
            .await
            .unwrap();
        assert_eq!(c.take_flash(b"h").await.unwrap(), None);
        c.set_flash(b"h", Some("hello")).await.unwrap();
        assert_eq!(c.take_flash(b"h").await.unwrap().as_deref(), Some("hello"));
        assert_eq!(c.take_flash(b"h").await.unwrap(), None);
        assert_eq!(c.take_flash(b"missing").await.unwrap(), None);
    }

    #[tokio::test]
    async fn purge_removes_idle_and_expired_sessions() {
        let store = Store::open_in_memory().await.unwrap();
        let c = store.console();
        let at = t("2026-11-01T00:00:00Z");
        c.create_session(b"old", "u", "x", at, at + Duration::days(7))
            .await
            .unwrap();
        c.create_session(
            b"new",
            "u",
            "x",
            at + Duration::hours(11),
            at + Duration::days(7),
        )
        .await
        .unwrap();
        let n = c
            .purge_sessions(at + Duration::hours(12), Duration::hours(12))
            .await
            .unwrap();
        assert_eq!(n, 1);
        assert!(c.session(b"new").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn oauth_state_is_single_use() {
        let store = Store::open_in_memory().await.unwrap();
        let c = store.console();
        let at = t("2026-11-01T00:00:00Z");
        let login = OAuthFlow {
            provider: crate::IdentityKind::Discord,
            intent: OAuthIntent::Login,
            nonce_hash: None,
            session_hash: None,
        };
        c.create_oauth_state(b"s", b"b", &login, at, at + Duration::minutes(10))
            .await
            .unwrap();
        let pending = c.consume_oauth_state(b"s").await.unwrap().unwrap();
        assert_eq!(pending.binding_hash, b"b");
        assert_eq!(pending.expires_at, at + Duration::minutes(10));
        assert_eq!(pending.flow, login);
        assert!(c.consume_oauth_state(b"s").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn oauth_state_keeps_line_nonce_and_bind_session() {
        let store = Store::open_in_memory().await.unwrap();
        let c = store.console();
        let at = t("2026-11-01T00:00:00Z");
        let bind = OAuthFlow {
            provider: crate::IdentityKind::Line,
            intent: OAuthIntent::Bind,
            nonce_hash: Some(b"nonce-hash".to_vec()),
            session_hash: Some(b"session-hash".to_vec()),
        };
        c.create_oauth_state(b"s2", b"sess", &bind, at, at + Duration::minutes(10))
            .await
            .unwrap();
        let pending = c.consume_oauth_state(b"s2").await.unwrap().unwrap();
        assert_eq!(pending.flow, bind);
        // An unknown state is no flow at all.
        assert!(c.consume_oauth_state(b"other").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn invite_lockout_after_five_failures() {
        let store = Store::open_in_memory().await.unwrap();
        let c = store.console();
        let at = t("2026-11-01T00:00:00Z");
        for i in 1..5 {
            assert_eq!(
                c.record_invite_failure("u", at).await.unwrap(),
                InviteFailure::Counted { remaining: 5 - i }
            );
            assert_eq!(c.invite_locked_until("u", at).await.unwrap(), None);
        }
        let until = at + INVITE_LOCKOUT;
        assert_eq!(
            c.record_invite_failure("u", at).await.unwrap(),
            InviteFailure::LockedUntil(until)
        );
        assert_eq!(c.invite_locked_until("u", at).await.unwrap(), Some(until));
        assert_eq!(c.invite_locked_until("other", at).await.unwrap(), None);
        assert_eq!(c.invite_locked_until("u", until).await.unwrap(), None);
        // A success clears the counter.
        c.record_invite_failure("u", until).await.unwrap();
        c.clear_invite_failures("u").await.unwrap();
        assert_eq!(
            c.record_invite_failure("u", until).await.unwrap(),
            InviteFailure::Counted { remaining: 4 }
        );
    }

    /// workspace-timezone D1: not set by default; set, cleared, validated,
    /// and scoped to the tenant.
    #[tokio::test]
    async fn timezone_set_clear_and_validate() {
        let store = Store::open_in_memory().await.unwrap();
        let a = store.operator().create_tenant("A", "o").await.unwrap();
        let b = store.operator().create_tenant("B", "o").await.unwrap();
        assert_eq!(a.timezone, None);
        let ta = store.tenant(a.id);
        let tb = store.tenant(b.id);
        assert_eq!(ta.info().await.unwrap().unwrap().timezone, None);

        assert!(ta.set_timezone(Some("Asia/Taipei")).await.unwrap());
        assert_eq!(
            ta.info().await.unwrap().unwrap().timezone.as_deref(),
            Some("Asia/Taipei")
        );
        assert_eq!(tb.info().await.unwrap().unwrap().timezone, None);

        let err = ta.set_timezone(Some("Taipei/Standard")).await.unwrap_err();
        assert!(
            matches!(err, crate::StoreError::InvalidArgument(_)),
            "{err}"
        );
        assert_eq!(
            ta.info().await.unwrap().unwrap().timezone.as_deref(),
            Some("Asia/Taipei")
        );

        assert!(ta.set_timezone(None).await.unwrap());
        assert_eq!(ta.info().await.unwrap().unwrap().timezone, None);

        let other = store.tenant(agents_core::TenantId::random());
        assert!(!other.set_timezone(Some("UTC")).await.unwrap());
    }

    #[tokio::test]
    async fn rename_and_binding_count() {
        let store = Store::open_in_memory().await.unwrap();
        let tenant = store.operator().create_tenant("A", "o").await.unwrap();
        let ts = store.tenant(tenant.id);
        assert!(ts.rename("  B  ").await.unwrap());
        assert_eq!(ts.info().await.unwrap().unwrap().name, "B");
        assert!(ts.rename(" ").await.is_err());
        assert_eq!(ts.count_channel_bindings().await.unwrap(), 0);
        let other = store.tenant(agents_core::TenantId::random());
        assert!(!other.rename("x").await.unwrap());
    }
}
