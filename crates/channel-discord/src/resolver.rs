//! Per-event tenant resolution on the platform's shared bot
//! (shared-discord-bot design D3).
//!
//! The shared bot's single gateway connection serves many tenants, so every
//! event is first mapped to one tenant through a [`TenantResolver`]: guild
//! events by the guild's claim, direct messages by the sender's
//! direct-message workspace. The resolved tenant is the only tenant source
//! for the rest of the event's handling; nothing derived from event content
//! (a proposal id, a channel id) may select a tenant.
//! [`TenantResolver::proposal_tenant`] exists only to be *compared* with the
//! resolved tenant.

use std::collections::HashMap;
use std::sync::Mutex;

use agents_core::TenantId;
use agents_store::{IdentityKind, OperatorStore, ProposalId};
use async_trait::async_trait;

/// The tenant a direct message to the shared bot belongs to
/// (discord-direct-messages "共用 bot 的私訊工作區").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DmResolution {
    Tenant(TenantId),
    /// The user owns several shared-mode tenants and has not chosen (or
    /// chose one that is no longer a candidate): ask them to choose in the
    /// console; nothing runs.
    Ambiguous,
    /// Not an owner of any active shared-mode tenant: ignored silently.
    None,
}

/// Maps shared-bot events to tenants. Implementations fail closed: a lookup
/// error resolves to "no tenant".
#[async_trait]
pub trait TenantResolver: Send + Sync {
    /// The tenant that claimed `guild_id`, provided it is active and still
    /// uses the shared bot.
    async fn guild_tenant(&self, guild_id: &str) -> Option<TenantId>;
    /// The tenant the direct messages of Discord user `user_id` go to.
    async fn dm_tenant(&self, user_id: &str) -> DmResolution;
    /// The tenant proposal `proposal_id` (unvalidated user input) belongs
    /// to. Only for comparison with an already resolved tenant.
    async fn proposal_tenant(&self, proposal_id: &str) -> Option<TenantId>;
}

/// [`TenantResolver`] over the platform store (no caching: every event
/// reads the current claims, statuses and modes).
#[derive(Debug, Clone)]
pub struct StoreResolver {
    store: OperatorStore,
}

impl StoreResolver {
    pub fn new(store: OperatorStore) -> Self {
        Self { store }
    }
}

#[async_trait]
impl TenantResolver for StoreResolver {
    async fn guild_tenant(&self, guild_id: &str) -> Option<TenantId> {
        match self.store.shared_guild_tenant(guild_id).await {
            Ok(t) => t,
            Err(e) => {
                tracing::error!(guild_id = %guild_id, error = %e, "guild tenant lookup failed");
                None
            }
        }
    }

    /// `user_id` is a Discord user id: the tenant is resolved for the person
    /// bound to it (console-line-login D6); no person, no tenant.
    async fn dm_tenant(&self, user_id: &str) -> DmResolution {
        let person = match self
            .store
            .accounts()
            .person_by_identity(IdentityKind::Discord, user_id)
            .await
        {
            Ok(Some(p)) => p,
            Ok(None) => return DmResolution::None,
            Err(e) => {
                tracing::error!(error = %e, "direct-message person lookup failed");
                return DmResolution::None;
            }
        };
        let user_id = person.as_str();
        let candidates = match self.store.dm_candidate_tenants(user_id).await {
            Ok(c) => c,
            Err(e) => {
                tracing::error!(error = %e, "direct-message candidate lookup failed");
                return DmResolution::None;
            }
        };
        match candidates.as_slice() {
            [] => DmResolution::None,
            [only] => DmResolution::Tenant(*only),
            _ => match self.store.dm_workspace(user_id).await {
                Ok(Some(chosen)) if candidates.contains(&chosen) => DmResolution::Tenant(chosen),
                Ok(_) => DmResolution::Ambiguous,
                Err(e) => {
                    tracing::error!(error = %e, "direct-message workspace lookup failed");
                    DmResolution::Ambiguous
                }
            },
        }
    }

    async fn proposal_tenant(&self, proposal_id: &str) -> Option<TenantId> {
        let id: ProposalId = proposal_id.parse().ok()?;
        match self.store.proposal_tenant(id).await {
            Ok(t) => t,
            Err(e) => {
                tracing::error!(error = %e, "proposal tenant lookup failed");
                None
            }
        }
    }
}

/// In-memory [`TenantResolver`] for tests and fixed setups. Changes take
/// effect on the next lookup.
#[derive(Debug, Default)]
pub struct StaticResolver {
    guilds: Mutex<HashMap<String, TenantId>>,
    dms: Mutex<HashMap<String, DmResolution>>,
    proposals: Mutex<HashMap<String, TenantId>>,
}

impl StaticResolver {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_guild(self, guild_id: &str, tenant: TenantId) -> Self {
        self.set_guild(guild_id, Some(tenant));
        self
    }

    pub fn with_dm(self, user_id: &str, resolution: DmResolution) -> Self {
        self.set_dm(user_id, resolution);
        self
    }

    pub fn with_proposal(self, proposal_id: &str, tenant: TenantId) -> Self {
        self.proposals
            .lock()
            .expect("resolver lock")
            .insert(proposal_id.to_owned(), tenant);
        self
    }

    /// Sets (or with `None` removes) the tenant of a guild.
    pub fn set_guild(&self, guild_id: &str, tenant: Option<TenantId>) {
        let mut guilds = self.guilds.lock().expect("resolver lock");
        match tenant {
            Some(t) => guilds.insert(guild_id.to_owned(), t),
            None => guilds.remove(guild_id),
        };
    }

    pub fn set_dm(&self, user_id: &str, resolution: DmResolution) {
        self.dms
            .lock()
            .expect("resolver lock")
            .insert(user_id.to_owned(), resolution);
    }
}

#[async_trait]
impl TenantResolver for StaticResolver {
    async fn guild_tenant(&self, guild_id: &str) -> Option<TenantId> {
        self.guilds
            .lock()
            .expect("resolver lock")
            .get(guild_id)
            .copied()
    }

    async fn dm_tenant(&self, user_id: &str) -> DmResolution {
        self.dms
            .lock()
            .expect("resolver lock")
            .get(user_id)
            .copied()
            .unwrap_or(DmResolution::None)
    }

    async fn proposal_tenant(&self, proposal_id: &str) -> Option<TenantId> {
        self.proposals
            .lock()
            .expect("resolver lock")
            .get(proposal_id)
            .copied()
    }
}
