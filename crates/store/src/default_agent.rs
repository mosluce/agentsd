//! The tenant's default agent (owner-dm-agent), which answers direct
//! messages from its owners, and resetting a direct-message conversation.

use agents_core::AgentKey;

use crate::tenant::TenantStore;
use crate::{Result, StoreError, now, parse_agent_key};

impl TenantStore {
    /// The tenant's default agent, or `None` if none is set (or the
    /// stored agent no longer exists).
    pub async fn default_agent(&self) -> Result<Option<AgentKey>> {
        let key: Option<String> = sqlx::query_scalar(
            "SELECT a.agent_key FROM tenants t
             JOIN agents a ON a.tenant_id = t.id AND a.agent_key = t.default_agent_key
             WHERE t.id = ?",
        )
        .bind(&self.tid)
        .fetch_optional(&self.pool)
        .await?;
        key.as_deref().map(parse_agent_key).transpose()
    }

    /// Sets (`Some`) or clears (`None`) the tenant's default agent.
    /// [`StoreError::NotFound`] if `agent` is not an agent of this tenant
    /// (another tenant's agent is indistinguishable from a missing one).
    pub async fn set_default_agent(&self, agent: Option<AgentKey>) -> Result<()> {
        let done = match agent {
            Some(key) => {
                sqlx::query(
                    "UPDATE tenants SET default_agent_key = ?, updated_at = ?
                     WHERE id = ? AND EXISTS (
                         SELECT 1 FROM agents WHERE tenant_id = ? AND agent_key = ?)",
                )
                .bind(key.to_string())
                .bind(now())
                .bind(&self.tid)
                .bind(&self.tid)
                .bind(key.to_string())
                .execute(&self.pool)
                .await?
            }
            None => {
                sqlx::query(
                    "UPDATE tenants SET default_agent_key = NULL, updated_at = ? WHERE id = ?",
                )
                .bind(now())
                .bind(&self.tid)
                .execute(&self.pool)
                .await?
            }
        };
        if done.rows_affected() == 0 {
            return Err(StoreError::NotFound(match agent {
                Some(key) => format!("agent {key}"),
                None => "tenant".to_owned(),
            }));
        }
        Ok(())
    }

    /// Supersedes every active conversation of this tenant's agents under
    /// `(channel_kind, conversation_key)` (all agents, so switching the
    /// default agent back never resumes an old history). Their
    /// messages are kept; the next run starts an empty conversation.
    /// Returns how many conversations were superseded.
    pub async fn supersede_conversations_by_key(
        &self,
        channel_kind: &str,
        conversation_key: &str,
    ) -> Result<u64> {
        let done = sqlx::query(
            "UPDATE conversations SET superseded_at = ?
             WHERE tenant_id = ? AND channel_kind = ? AND conversation_key = ?
               AND superseded_at IS NULL",
        )
        .bind(now())
        .bind(&self.tid)
        .bind(channel_kind)
        .bind(conversation_key)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected())
    }
}
