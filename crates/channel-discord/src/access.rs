//! Guild allow-list and admin checks.
//!
//! Every bot connection belongs to exactly one tenant, and its router and
//! commands consult that tenant's [`TenantAccess`]: only the tenant's allowed
//! guilds are served, and only the tenant's admins (console members, or
//! holders of one of the tenant's admin roles in that guild) may run
//! management commands. [`crate::store_backends::StoreAccess`] implements it
//! on the tenant-scoped store; [`AccessPolicy`] is a static implementation
//! (tests and fixed setups).

use std::collections::HashSet;

use async_trait::async_trait;

use crate::backend::BackendError;

/// The user invoking a command in a guild, with the roles they hold there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invoker {
    /// Guild the command was run in (management commands are guild-only).
    pub guild_id: String,
    pub user_id: String,
    pub role_ids: Vec<String>,
}

/// Access decisions of one tenant's bot.
#[async_trait]
pub trait TenantAccess: Send + Sync {
    /// Whether the tenant allows its bot to serve `guild_id`.
    async fn check_guild(&self, guild_id: &str) -> Result<bool, BackendError>;
    /// Whether `invoker` may run management commands for the tenant in
    /// `invoker.guild_id`.
    async fn check_admin(&self, invoker: &Invoker) -> Result<bool, BackendError>;
    /// Whether Discord user `user_id` is an owner of the tenant (the only
    /// users whose direct messages the bot handles). Callers treat an error
    /// as "not an owner".
    async fn check_owner(&self, user_id: &str) -> Result<bool, BackendError>;
}

/// The lists an [`AccessPolicy`] is built from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccessLists {
    /// Guild ids the bot serves; events from other guilds are ignored.
    pub allowed_guilds: Vec<String>,
    pub admin_user_ids: Vec<String>,
    pub admin_role_ids: Vec<String>,
}

/// Static access policy: allowed guilds, admin user ids and admin role ids
/// (roles count in every allowed guild).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccessPolicy {
    allowed_guilds: HashSet<String>,
    admin_users: HashSet<String>,
    admin_roles: HashSet<String>,
    owners: HashSet<String>,
}

impl AccessPolicy {
    pub fn new(config: &AccessLists) -> Self {
        Self {
            allowed_guilds: config.allowed_guilds.iter().cloned().collect(),
            admin_users: config.admin_user_ids.iter().cloned().collect(),
            admin_roles: config.admin_role_ids.iter().cloned().collect(),
            owners: HashSet::new(),
        }
    }

    /// The same policy with `owners` (Discord user ids) as the tenant's
    /// owners.
    pub fn with_owners<I, S>(mut self, owners: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.owners = owners.into_iter().map(Into::into).collect();
        self
    }

    pub fn is_owner(&self, user_id: &str) -> bool {
        self.owners.contains(user_id)
    }

    /// Whether events from `guild_id` should be handled. Direct messages
    /// (no guild) are never handled.
    pub fn guild_allowed(&self, guild_id: Option<&str>) -> bool {
        guild_id.is_some_and(|g| self.allowed_guilds.contains(g))
    }

    pub fn allowed_guilds(&self) -> impl Iterator<Item = &str> {
        self.allowed_guilds.iter().map(String::as_str)
    }

    /// Admins are listed by user id, or hold any of the admin roles.
    pub fn is_admin(&self, invoker: &Invoker) -> bool {
        self.admin_users.contains(&invoker.user_id)
            || invoker
                .role_ids
                .iter()
                .any(|r| self.admin_roles.contains(r))
    }
}

#[async_trait]
impl TenantAccess for AccessPolicy {
    async fn check_guild(&self, guild_id: &str) -> Result<bool, BackendError> {
        Ok(self.guild_allowed(Some(guild_id)))
    }

    async fn check_admin(&self, invoker: &Invoker) -> Result<bool, BackendError> {
        Ok(self.is_admin(invoker))
    }

    async fn check_owner(&self, user_id: &str) -> Result<bool, BackendError> {
        Ok(self.is_owner(user_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> AccessPolicy {
        AccessPolicy::new(&AccessLists {
            allowed_guilds: vec!["100".into()],
            admin_user_ids: vec!["1".into()],
            admin_role_ids: vec!["50".into()],
        })
    }

    fn invoker(user: &str, roles: &[&str]) -> Invoker {
        Invoker {
            guild_id: "100".into(),
            user_id: user.into(),
            role_ids: roles.iter().map(|r| r.to_string()).collect(),
        }
    }

    #[test]
    fn guild_allow_list() {
        let p = policy();
        assert!(p.guild_allowed(Some("100")));
        assert!(!p.guild_allowed(Some("200")));
        assert!(!p.guild_allowed(None));
    }

    #[test]
    fn admin_by_user_id_or_role() {
        let p = policy();
        assert!(p.is_admin(&invoker("1", &[])));
        assert!(p.is_admin(&invoker("2", &["7", "50"])));
        assert!(!p.is_admin(&invoker("2", &["7"])));
        assert!(!p.is_admin(&invoker("2", &[])));
    }

    #[tokio::test]
    async fn trait_matches_inherent_checks() {
        let p = policy();
        assert!(p.check_guild("100").await.unwrap());
        assert!(!p.check_guild("200").await.unwrap());
        assert!(p.check_admin(&invoker("1", &[])).await.unwrap());
        assert!(!p.check_admin(&invoker("2", &[])).await.unwrap());
    }
}
