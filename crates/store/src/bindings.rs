//! Channel → agent bindings of a tenant.

use agents_core::{AgentId, AgentKey};
use chrono::{DateTime, Utc};

use crate::agents::AgentRef;
use crate::tenant::TenantStore;
use crate::{Result, StoreError, now, parse_agent_id, parse_agent_key};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelBinding {
    pub channel_kind: String,
    pub channel_key: String,
    pub agent_key: AgentKey,
    /// The bound agent's current slug.
    pub agent_slug: AgentId,
    /// Channel-specific id of the admin who created the binding.
    pub bound_by: String,
    pub bound_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct BindingRow {
    channel_kind: String,
    channel_key: String,
    agent_key: String,
    slug: String,
    bound_by: String,
    bound_at: DateTime<Utc>,
}

impl TryFrom<BindingRow> for ChannelBinding {
    type Error = StoreError;
    fn try_from(r: BindingRow) -> Result<Self> {
        Ok(Self {
            channel_kind: r.channel_kind,
            channel_key: r.channel_key,
            agent_key: parse_agent_key(&r.agent_key)?,
            agent_slug: parse_agent_id(r.slug)?,
            bound_by: r.bound_by,
            bound_at: r.bound_at,
        })
    }
}

const SELECT_BINDING: &str =
    "SELECT b.channel_kind, b.channel_key, b.agent_key, a.slug, b.bound_by, b.bound_at
     FROM channel_bindings b
     JOIN agents a ON a.tenant_id = b.tenant_id AND a.agent_key = b.agent_key";

async fn previous<'e, E>(executor: E, tid: &str, kind: &str, key: &str) -> Result<Option<AgentRef>>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT b.agent_key, a.slug FROM channel_bindings b
         JOIN agents a ON a.tenant_id = b.tenant_id AND a.agent_key = b.agent_key
         WHERE b.tenant_id = ? AND b.channel_kind = ? AND b.channel_key = ?",
    )
    .bind(tid)
    .bind(kind)
    .bind(key)
    .fetch_optional(executor)
    .await?;
    row.map(|(k, s)| {
        Ok(AgentRef {
            key: parse_agent_key(&k)?,
            slug: parse_agent_id(s)?,
        })
    })
    .transpose()
}

impl TenantStore {
    /// Binds a channel to this tenant's agent `agent`, replacing any existing
    /// binding of this tenant. Returns the previously bound agent, if any.
    /// [`StoreError::NotFound`] if the tenant has no such agent.
    pub async fn bind_channel(
        &self,
        channel_kind: &str,
        channel_key: &str,
        agent: AgentKey,
        bound_by: &str,
    ) -> Result<Option<AgentRef>> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let previous_binding = previous(&mut *tx, &self.tid, channel_kind, channel_key).await?;
        let res = sqlx::query(
            "INSERT INTO channel_bindings (tenant_id, channel_kind, channel_key, agent_key, bound_by, bound_at)
             VALUES (?, ?, ?, ?, ?, ?)
             ON CONFLICT (tenant_id, channel_kind, channel_key) DO UPDATE SET
                agent_key = excluded.agent_key,
                bound_by = excluded.bound_by,
                bound_at = excluded.bound_at",
        )
        .bind(&self.tid)
        .bind(channel_kind)
        .bind(channel_key)
        .bind(agent.to_string())
        .bind(bound_by)
        .bind(now())
        .execute(&mut *tx)
        .await;
        match res {
            Ok(_) => {}
            Err(e) if crate::is_foreign_key_violation(&e) => {
                return Err(StoreError::NotFound(format!("agent {agent}")));
            }
            Err(e) => return Err(e.into()),
        }
        tx.commit().await?;
        Ok(previous_binding)
    }

    /// Removes this tenant's binding of a channel. Returns the agent it was
    /// bound to, if any.
    pub async fn unbind_channel(
        &self,
        channel_kind: &str,
        channel_key: &str,
    ) -> Result<Option<AgentRef>> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let previous_binding = previous(&mut *tx, &self.tid, channel_kind, channel_key).await?;
        sqlx::query(
            "DELETE FROM channel_bindings WHERE tenant_id = ? AND channel_kind = ? AND channel_key = ?",
        )
        .bind(&self.tid)
        .bind(channel_kind)
        .bind(channel_key)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(previous_binding)
    }

    /// Which of this tenant's agents a channel is bound to.
    pub async fn channel_binding(
        &self,
        channel_kind: &str,
        channel_key: &str,
    ) -> Result<Option<ChannelBinding>> {
        let sql = format!(
            "{SELECT_BINDING} WHERE b.tenant_id = ? AND b.channel_kind = ? AND b.channel_key = ?"
        );
        sqlx::query_as::<_, BindingRow>(sqlx::AssertSqlSafe(sql))
            .bind(&self.tid)
            .bind(channel_kind)
            .bind(channel_key)
            .fetch_optional(&self.pool)
            .await?
            .map(ChannelBinding::try_from)
            .transpose()
    }

    /// The channels bound to this tenant's agent `agent`.
    pub async fn list_channel_bindings(&self, agent: AgentKey) -> Result<Vec<ChannelBinding>> {
        let sql = format!(
            "{SELECT_BINDING} WHERE b.tenant_id = ? AND b.agent_key = ?
             ORDER BY b.channel_kind, b.channel_key"
        );
        sqlx::query_as::<_, BindingRow>(sqlx::AssertSqlSafe(sql))
            .bind(&self.tid)
            .bind(agent.to_string())
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(ChannelBinding::try_from)
            .collect()
    }
}
