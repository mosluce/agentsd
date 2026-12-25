//! Discord gateway connection state reported by the ingress
//! (inbound-ingress-split D8), read by the console.
//!
//! The ingress writes a row per connection (`own:<tenant id>` or `shared`)
//! whenever its state or guild list changes, and refreshes `updated_at` with
//! a heartbeat. A reader treats a row older than its staleness limit as
//! "unknown" (the ingress is not running).

use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

use crate::{Result, StoreError, ts};

/// The connection key of the platform shared bot.
pub const SHARED_CONNECTION: &str = "shared";

/// The connection key of a tenant's own bot.
pub fn own_connection(tenant: agents_core::TenantId) -> String {
    format!("own:{tenant}")
}

/// State of one gateway connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionStatus {
    Connecting,
    Connected,
    /// Authentication failed (close code 4004).
    Invalid,
    /// Message Content Intent not enabled (close code 4014).
    IntentMissing,
    Suspended,
    /// Not connected and not retrying (e.g. shared bot disabled).
    Offline,
}

impl ConnectionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Connected => "connected",
            Self::Invalid => "invalid",
            Self::IntentMissing => "intent_missing",
            Self::Suspended => "suspended",
            Self::Offline => "offline",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Some(match raw {
            "connecting" => Self::Connecting,
            "connected" => Self::Connected,
            "invalid" => Self::Invalid,
            "intent_missing" => Self::IntentMissing,
            "suspended" => Self::Suspended,
            "offline" => Self::Offline,
            _ => return None,
        })
    }
}

/// A guild the connection's bot is in.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ConnectionGuild {
    pub id: String,
    pub name: String,
}

/// One stored connection row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordConnection {
    pub connection: String,
    pub status: ConnectionStatus,
    pub guilds: Vec<ConnectionGuild>,
    pub updated_at: DateTime<Utc>,
}

/// Access to `discord_connections` (`store.discord_connections()`).
#[derive(Clone)]
pub struct DiscordConnectionStore {
    pool: SqlitePool,
}

impl crate::Store {
    /// Gateway connection state reported by the ingress.
    pub fn discord_connections(&self) -> DiscordConnectionStore {
        DiscordConnectionStore {
            pool: self.pool.clone(),
        }
    }
}

type ConnectionRow = (String, String, String, DateTime<Utc>);

fn from_row((connection, status, guilds, updated_at): ConnectionRow) -> Result<DiscordConnection> {
    let status = ConnectionStatus::parse(&status)
        .ok_or_else(|| StoreError::Corrupt(format!("unknown connection status {status:?}")))?;
    let guilds = serde_json::from_str(&guilds)
        .map_err(|e| StoreError::Corrupt(format!("invalid connection guilds: {e}")))?;
    Ok(DiscordConnection {
        connection,
        status,
        guilds,
        updated_at,
    })
}

impl DiscordConnectionStore {
    /// Inserts or replaces the row of `connection`.
    pub async fn upsert(
        &self,
        connection: &str,
        status: ConnectionStatus,
        guilds: &[ConnectionGuild],
        at: DateTime<Utc>,
    ) -> Result<()> {
        let guilds = serde_json::to_string(guilds)
            .map_err(|e| StoreError::InvalidArgument(format!("connection guilds: {e}")))?;
        let mut tx = crate::begin_write(&self.pool).await?;
        sqlx::query(
            "INSERT INTO discord_connections (connection, status, guilds, updated_at) \
             VALUES (?, ?, ?, ?) \
             ON CONFLICT (connection) DO UPDATE SET \
               status = excluded.status, guilds = excluded.guilds, \
               updated_at = excluded.updated_at",
        )
        .bind(connection)
        .bind(status.as_str())
        .bind(guilds)
        .bind(ts(at))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Sets `updated_at = at` on the rows of `connections` (unknown ones are
    /// ignored).
    pub async fn heartbeat(&self, connections: &[String], at: DateTime<Utc>) -> Result<()> {
        if connections.is_empty() {
            return Ok(());
        }
        let mut tx = crate::begin_write(&self.pool).await?;
        for connection in connections {
            sqlx::query("UPDATE discord_connections SET updated_at = ? WHERE connection = ?")
                .bind(ts(at))
                .bind(connection)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Deletes the row of `connection` (tenant deleted or bot removed).
    pub async fn remove(&self, connection: &str) -> Result<()> {
        let mut tx = crate::begin_write(&self.pool).await?;
        sqlx::query("DELETE FROM discord_connections WHERE connection = ?")
            .bind(connection)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn get(&self, connection: &str) -> Result<Option<DiscordConnection>> {
        let row: Option<ConnectionRow> = sqlx::query_as(
            "SELECT connection, status, guilds, updated_at FROM discord_connections \
             WHERE connection = ?",
        )
        .bind(connection)
        .fetch_optional(&self.pool)
        .await?;
        row.map(from_row).transpose()
    }

    pub async fn list(&self) -> Result<Vec<DiscordConnection>> {
        let rows: Vec<ConnectionRow> = sqlx::query_as(
            "SELECT connection, status, guilds, updated_at FROM discord_connections \
             ORDER BY connection",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(from_row).collect()
    }
}

#[cfg(test)]
mod tests {
    use agents_core::TenantId;
    use chrono::Duration;

    use super::*;
    use crate::{Store, TenantEventKind, now};

    fn guild(id: &str, name: &str) -> ConnectionGuild {
        ConnectionGuild {
            id: id.to_owned(),
            name: name.to_owned(),
        }
    }

    #[tokio::test]
    async fn upsert_inserts_then_replaces() {
        let store = Store::open_in_memory().await.unwrap();
        let q = store.discord_connections();
        let t0 = now();
        assert_eq!(q.get(SHARED_CONNECTION).await.unwrap(), None);

        q.upsert(SHARED_CONNECTION, ConnectionStatus::Connecting, &[], t0)
            .await
            .unwrap();
        let row = q.get(SHARED_CONNECTION).await.unwrap().unwrap();
        assert_eq!(row.status, ConnectionStatus::Connecting);
        assert!(row.guilds.is_empty());
        assert_eq!(row.updated_at, t0);

        let t1 = t0 + Duration::seconds(5);
        let guilds = vec![guild("1", "One"), guild("2", "Two \"quoted\"")];
        q.upsert(SHARED_CONNECTION, ConnectionStatus::Connected, &guilds, t1)
            .await
            .unwrap();
        let row = q.get(SHARED_CONNECTION).await.unwrap().unwrap();
        assert_eq!(
            row,
            DiscordConnection {
                connection: SHARED_CONNECTION.to_owned(),
                status: ConnectionStatus::Connected,
                guilds,
                updated_at: t1,
            }
        );
        assert_eq!(q.list().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn heartbeat_touches_only_listed_existing_rows() {
        let store = Store::open_in_memory().await.unwrap();
        let q = store.discord_connections();
        let own = own_connection(TenantId::from_u128(7));
        let t0 = now();
        q.upsert(&own, ConnectionStatus::Connected, &[guild("9", "G")], t0)
            .await
            .unwrap();
        q.upsert(SHARED_CONNECTION, ConnectionStatus::Offline, &[], t0)
            .await
            .unwrap();

        let t1 = t0 + Duration::seconds(20);
        q.heartbeat(&[own.clone(), "own:unknown".to_owned()], t1)
            .await
            .unwrap();
        let rows = q.list().await.unwrap();
        assert_eq!(rows.len(), 2, "unknown connections are not created");
        let own_row = q.get(&own).await.unwrap().unwrap();
        assert_eq!(own_row.updated_at, t1);
        assert_eq!(own_row.status, ConnectionStatus::Connected);
        assert_eq!(own_row.guilds, [guild("9", "G")]);
        let shared = q.get(SHARED_CONNECTION).await.unwrap().unwrap();
        assert_eq!(shared.updated_at, t0);

        q.heartbeat(&[], t1).await.unwrap();
    }

    #[tokio::test]
    async fn remove_and_list_order() {
        let store = Store::open_in_memory().await.unwrap();
        let q = store.discord_connections();
        let own = own_connection(TenantId::from_u128(7));
        let t = now();
        q.upsert(SHARED_CONNECTION, ConnectionStatus::Invalid, &[], t)
            .await
            .unwrap();
        q.upsert(&own, ConnectionStatus::IntentMissing, &[], t)
            .await
            .unwrap();
        let names: Vec<_> = q
            .list()
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.connection)
            .collect();
        assert_eq!(names, [own.clone(), SHARED_CONNECTION.to_owned()]);

        q.remove(&own).await.unwrap();
        assert_eq!(q.get(&own).await.unwrap(), None);
        q.remove(&own).await.unwrap();
        assert_eq!(q.list().await.unwrap().len(), 1);
    }

    #[test]
    fn status_round_trips() {
        for s in [
            ConnectionStatus::Connecting,
            ConnectionStatus::Connected,
            ConnectionStatus::Invalid,
            ConnectionStatus::IntentMissing,
            ConnectionStatus::Suspended,
            ConnectionStatus::Offline,
        ] {
            assert_eq!(ConnectionStatus::parse(s.as_str()), Some(s));
        }
        assert_eq!(ConnectionStatus::parse("bogus"), None);
    }

    #[tokio::test]
    async fn corrupt_status_is_reported() {
        let store = Store::open_in_memory().await.unwrap();
        sqlx::query(
            "INSERT INTO discord_connections (connection, status, guilds, updated_at) \
             VALUES ('shared', 'bogus', '[]', ?)",
        )
        .bind(now())
        .execute(store.pool())
        .await
        .unwrap();
        assert!(matches!(
            store.discord_connections().get(SHARED_CONNECTION).await,
            Err(StoreError::Corrupt(_))
        ));
    }

    #[tokio::test]
    async fn tenant_events_accept_guild_change_kinds() {
        let store = Store::open_in_memory().await.unwrap();
        let tenant = store.operator().create_tenant("t", "owner").await.unwrap();
        let ops = store.operator();
        let cursor = ops.latest_event_id().await.unwrap();
        ops.append_event(tenant.id, TenantEventKind::GuildsChanged)
            .await
            .unwrap();
        ops.append_event(tenant.id, TenantEventKind::SharedGuildsChanged)
            .await
            .unwrap();
        let kinds: Vec<_> = ops
            .events_after(cursor, 10)
            .await
            .unwrap()
            .into_iter()
            .map(|e| (e.tenant_id, e.kind))
            .collect();
        assert_eq!(
            kinds,
            [
                (tenant.id, TenantEventKind::GuildsChanged),
                (tenant.id, TenantEventKind::SharedGuildsChanged),
            ]
        );
        let raw: Vec<String> =
            sqlx::query_scalar("SELECT kind FROM tenant_events WHERE id > ? ORDER BY id")
                .bind(cursor)
                .fetch_all(store.pool())
                .await
                .unwrap();
        assert_eq!(raw, ["guilds_changed", "shared_guilds_changed"]);
    }
}
