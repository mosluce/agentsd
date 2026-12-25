//! Tenant-scoped implementations of the adapter's access, binding and agent
//! lookups on top of [`TenantStore`].
//!
//! Each value wraps the [`TenantStore`] of the tenant that owns the bot, so
//! every query carries that tenant's id: a binding can only point at the
//! tenant's own agents, an agent slug of another tenant is simply not found,
//! and only the tenant's members and admin roles count as admins.

use agents_core::{AgentId, TenantRole};
use agents_store::{IdentityKind, TenantStore};
use async_trait::async_trait;

use crate::access::{Invoker, TenantAccess};
use crate::backend::{AgentDirectory, AgentInfo, BackendError, Bindings};

fn backend(e: impl std::fmt::Display) -> BackendError {
    BackendError(e.to_string())
}

/// [`TenantAccess`] over the tenant's allowed guilds (`tenant_guilds`),
/// console members (`tenant_members`) and admin roles
/// (`tenant_admin_roles`).
#[derive(Debug, Clone)]
pub struct StoreAccess {
    store: TenantStore,
}

impl StoreAccess {
    pub fn new(store: TenantStore) -> Self {
        Self { store }
    }
}

#[async_trait]
impl TenantAccess for StoreAccess {
    async fn check_guild(&self, guild_id: &str) -> Result<bool, BackendError> {
        self.store.is_guild_allowed(guild_id).await.map_err(backend)
    }

    /// A console member of the tenant (any role; found through the person
    /// bound to the invoker's Discord identity), or a holder of one of the
    /// tenant's admin roles configured for this very guild.
    async fn check_admin(&self, invoker: &Invoker) -> Result<bool, BackendError> {
        if self
            .store
            .member_by_identity(IdentityKind::Discord, &invoker.user_id)
            .await
            .map_err(backend)?
            .is_some()
        {
            return Ok(true);
        }
        if invoker.role_ids.is_empty() {
            return Ok(false);
        }
        let roles = self.store.admin_roles().await.map_err(backend)?;
        Ok(roles
            .iter()
            .any(|r| r.guild_id == invoker.guild_id && invoker.role_ids.contains(&r.role_id)))
    }

    /// A console member of the tenant with the owner role, found through
    /// the person bound to this Discord user id.
    async fn check_owner(&self, user_id: &str) -> Result<bool, BackendError> {
        Ok(self
            .store
            .member_by_identity(IdentityKind::Discord, user_id)
            .await
            .map_err(backend)?
            .is_some_and(|m| m.role == TenantRole::Owner))
    }
}

/// [`AgentDirectory`] over the tenant's agent definitions (by slug).
#[derive(Debug, Clone)]
pub struct StoreAgents {
    store: TenantStore,
}

impl StoreAgents {
    pub fn new(store: TenantStore) -> Self {
        Self { store }
    }
}

#[async_trait]
impl AgentDirectory for StoreAgents {
    async fn lookup(&self, agent: &AgentId) -> Option<AgentInfo> {
        match self.store.agent_record_by_slug(agent).await {
            Ok(record) => record.map(|r| AgentInfo {
                name: r.definition.name,
                disabled: r.definition.disabled,
            }),
            Err(e) => {
                tracing::error!(
                    tenant_id = %self.store.tenant_id(),
                    error = %e,
                    "agent lookup failed"
                );
                None
            }
        }
    }

    /// The tenant's `default_agent_key`, as the agent's slug.
    async fn default_agent(&self) -> Result<Option<AgentId>, BackendError> {
        let Some(key) = self.store.default_agent().await.map_err(backend)? else {
            return Ok(None);
        };
        Ok(self
            .store
            .agent_record(key)
            .await
            .map_err(backend)?
            .map(|r| r.definition.slug))
    }
}

/// [`Bindings`] of one channel kind over the tenant's `channel_bindings`.
#[derive(Debug, Clone)]
pub struct StoreBindings {
    store: TenantStore,
    channel_kind: String,
}

impl StoreBindings {
    pub fn new(store: TenantStore, channel_kind: impl Into<String>) -> Self {
        Self {
            store,
            channel_kind: channel_kind.into(),
        }
    }
}

#[async_trait]
impl Bindings for StoreBindings {
    async fn get(&self, channel_id: &str) -> Result<Option<AgentId>, BackendError> {
        Ok(self
            .store
            .channel_binding(&self.channel_kind, channel_id)
            .await
            .map_err(backend)?
            .map(|b| b.agent_slug))
    }

    async fn bind(
        &self,
        channel_id: &str,
        agent: &AgentId,
        by_user: &str,
    ) -> Result<Option<AgentId>, BackendError> {
        let Some(record) = self
            .store
            .agent_record_by_slug(agent)
            .await
            .map_err(backend)?
        else {
            return Err(BackendError(format!("unknown agent `{agent}`")));
        };
        Ok(self
            .store
            .bind_channel(&self.channel_kind, channel_id, record.key, by_user)
            .await
            .map_err(backend)?
            .map(|previous| previous.slug))
    }

    async fn unbind(&self, channel_id: &str) -> Result<Option<AgentId>, BackendError> {
        Ok(self
            .store
            .unbind_channel(&self.channel_kind, channel_id)
            .await
            .map_err(backend)?
            .map(|previous| previous.slug))
    }
}
