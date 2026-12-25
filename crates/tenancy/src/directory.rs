//! [`AgentDirectory`]: all agent definitions, cached in memory and kept in
//! step with the database (design D5).
//!
//! - **Reads** ([`AgentDirectory::get_in`], [`AgentDirectory::by_slug`],
//!   [`AgentDirectory::list`]) come from the cache and never touch the
//!   database. Every lookup is scoped by tenant except
//!   [`AgentDirectory::get`], which the runtime uses with keys it already
//!   resolved inside a tenant.
//! - **Writes** ([`AgentDirectory::create`], [`AgentDirectory::update`],
//!   [`AgentDirectory::set_disabled`], [`AgentDirectory::delete`]) go to the
//!   tenant's store first, then update the cache, then broadcast a
//!   [`DirectoryEvent`]. Writes are serialized.
//! - The runner fetches the spec at the start of every run, so a change
//!   only affects runs that start after it; runs in progress keep the spec
//!   they started with.
//!
//! # Workspaces
//!
//! Each agent's workspace is `<data_dir>/tenants/<tenant_id>/agents/<agent_key>/workspace`
//! ([`workspace_dir`]). Tenant ids and agent keys are UUIDs, so two
//! agents' workspaces are never equal or nested — also when two tenants use
//! the same slug — and renaming an agent never moves its files. The
//! directory creates the workspace together with the agent and removes the
//! agent's directory when the agent is deleted. Every directory it creates
//! (tenant, `agents`, agent, workspace) is mode `0700`: only the platform's
//! user can access tenant data on the host.
//!
//! # Deleting an agent
//!
//! 1. the agent is marked as being deleted: lookups no longer return it, so
//!    no new run starts;
//! 2. its runs in progress are cancelled (through the [`RunCanceller`]) and
//!    awaited, which removes their containers;
//! 3. its data is deleted from the store (usage records and run records
//!    stay);
//! 4. its directory and its run traces ([`agent_trace_dir`]) are removed.
//!
//! Removing a tenant also removes all of its run traces
//! ([`tenant_trace_dir`]): they hold tool argument excerpts
//! (run-cost-trace D5).

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard, Weak};

use agents_core::host_fs::create_private_dir_all;
use agents_core::{AgentId, AgentKey, AgentSpec, ResourceLimits, TenantId};
use agents_store::{AgentDefinition, AgentRecord, Store, StoreError};
use async_trait::async_trait;
use tokio::sync::{Mutex, broadcast};

/// Capacity of the [`DirectoryEvent`] channel; slow subscribers miss old
/// events (`RecvError::Lagged`) and should reload what they cache.
const EVENT_CAPACITY: usize = 256;

/// `<data_dir>/tenants/<tenant_id>`: everything on disk a tenant owns.
pub fn tenant_dir(data_dir: &Path, tenant: TenantId) -> PathBuf {
    data_dir.join("tenants").join(tenant.to_string())
}

/// `<data_dir>/tenants/<tenant_id>/agents/<agent_key>`.
pub fn agent_dir(data_dir: &Path, tenant: TenantId, key: AgentKey) -> PathBuf {
    tenant_dir(data_dir, tenant)
        .join("agents")
        .join(key.to_string())
}

/// `<data_dir>/tenants/<tenant_id>/agents/<agent_key>/workspace`, mounted
/// at `/workspace` in the agent's sandbox.
pub fn workspace_dir(data_dir: &Path, tenant: TenantId, key: AgentKey) -> PathBuf {
    agent_dir(data_dir, tenant, key).join("workspace")
}

/// Directory under `data_dir` holding the run traces; the same as
/// `agents_agent_loop::trace::TRACE_DIR` (this crate does not depend on
/// the loop).
pub const RUN_TRACE_DIR: &str = "runs";

/// `<data_dir>/runs/<tenant_id>`: every run trace of a tenant
/// (run-cost-trace D1).
pub fn tenant_trace_dir(data_dir: &Path, tenant: TenantId) -> PathBuf {
    data_dir.join(RUN_TRACE_DIR).join(tenant.to_string())
}

/// `<data_dir>/runs/<tenant_id>/<agent_key>`: every run trace of an agent.
pub fn agent_trace_dir(data_dir: &Path, tenant: TenantId, key: AgentKey) -> PathBuf {
    tenant_trace_dir(data_dir, tenant).join(key.to_string())
}

/// Platform settings the directory needs to turn definitions into specs.
#[derive(Debug, Clone, PartialEq)]
pub struct DirectoryConfig {
    pub data_dir: PathBuf,
    /// Container limits of agents that do not override them.
    pub default_resources: ResourceLimits,
}

/// Broadcast after a write has reached both the database and the cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectoryEvent {
    Created {
        tenant_id: TenantId,
        key: AgentKey,
    },
    /// The definition changed (including enabling / disabling).
    Updated {
        tenant_id: TenantId,
        key: AgentKey,
    },
    Deleted {
        tenant_id: TenantId,
        key: AgentKey,
    },
    /// All agents of a deleted tenant were dropped.
    TenantRemoved {
        tenant_id: TenantId,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum DirectoryError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("cannot prepare the agent workspace: {0}")]
    Workspace(#[source] io::Error),
}

/// Cancels the runs of an agent or a tenant and waits until they stopped.
/// Implemented by the agent runner.
#[async_trait]
pub trait RunCanceller: Send + Sync {
    /// Cancels the queued and running runs of `tenant`'s agent `key`;
    /// returns once they ended and every container left of the agent (from
    /// these runs or earlier ones) was removed. Returns how many runs were
    /// cancelled.
    async fn cancel_agent(&self, tenant: TenantId, key: AgentKey) -> usize;
    /// Like [`RunCanceller::cancel_agent`], for every agent of `tenant`.
    async fn cancel_tenant(&self, tenant: TenantId) -> usize;
}

struct Entry {
    spec: AgentSpec,
    /// Being deleted: hidden from lookups.
    deleting: bool,
}

#[derive(Default)]
struct Cache {
    agents: HashMap<AgentKey, Entry>,
    slugs: HashMap<(TenantId, AgentId), AgentKey>,
}

impl Cache {
    fn insert(&mut self, spec: AgentSpec) {
        if let Some(old) = self.agents.get(&spec.key) {
            let old_slug = (old.spec.tenant_id, old.spec.id.clone());
            if self.slugs.get(&old_slug) == Some(&spec.key) {
                self.slugs.remove(&old_slug);
            }
        }
        self.slugs
            .insert((spec.tenant_id, spec.id.clone()), spec.key);
        self.agents.insert(
            spec.key,
            Entry {
                spec,
                deleting: false,
            },
        );
    }

    fn remove(&mut self, key: AgentKey) -> Option<AgentSpec> {
        let entry = self.agents.remove(&key)?;
        let slug = (entry.spec.tenant_id, entry.spec.id.clone());
        if self.slugs.get(&slug) == Some(&key) {
            self.slugs.remove(&slug);
        }
        Some(entry.spec)
    }

    fn visible(&self, key: AgentKey) -> Option<&AgentSpec> {
        self.agents
            .get(&key)
            .filter(|e| !e.deleting)
            .map(|e| &e.spec)
    }
}

/// The agent directory; share it behind an `Arc`.
pub struct AgentDirectory {
    store: Store,
    config: DirectoryConfig,
    cache: RwLock<Cache>,
    writes: Mutex<()>,
    events: broadcast::Sender<DirectoryEvent>,
    canceller: OnceLock<Weak<dyn RunCanceller>>,
}

impl AgentDirectory {
    fn empty(store: Store, config: DirectoryConfig) -> Self {
        Self {
            store,
            config,
            cache: RwLock::default(),
            writes: Mutex::new(()),
            events: broadcast::channel(EVENT_CAPACITY).0,
            canceller: OnceLock::new(),
        }
    }

    /// Loads every agent of every tenant from the store and makes sure each
    /// workspace exists (a missing one is created; failing that is logged,
    /// the run reports it later).
    pub async fn load(store: Store, config: DirectoryConfig) -> Result<Self, DirectoryError> {
        let dir = Self::empty(store, config);
        let tenants = dir.store.operator().list_tenants().await?;
        let mut specs = Vec::new();
        for tenant in tenants {
            for record in dir.store.tenant(tenant.id).list_agents().await? {
                specs.push(dir.spec_of(&record));
            }
        }
        for spec in &specs {
            if let Err(e) = create_private_dir_all(&spec.workspace_dir) {
                tracing::warn!(tenant = %spec.tenant_id, agent = %spec.key, error = %e, "cannot create agent workspace");
            }
        }
        {
            let mut cache = dir.write_cache();
            for spec in specs {
                cache.insert(spec);
            }
        }
        Ok(dir)
    }

    /// The runner that cancels runs of deleted agents and removed tenants.
    /// Only the first call has an effect.
    pub fn set_canceller(&self, canceller: Weak<dyn RunCanceller>) {
        let _ = self.canceller.set(canceller);
    }

    pub fn config(&self) -> &DirectoryConfig {
        &self.config
    }

    /// Events broadcast after each write.
    pub fn subscribe(&self) -> broadcast::Receiver<DirectoryEvent> {
        self.events.subscribe()
    }

    fn read_cache(&self) -> RwLockReadGuard<'_, Cache> {
        self.cache.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write_cache(&self) -> RwLockWriteGuard<'_, Cache> {
        self.cache.write().unwrap_or_else(|e| e.into_inner())
    }

    fn spec_of(&self, record: &AgentRecord) -> AgentSpec {
        record.to_spec(
            workspace_dir(&self.config.data_dir, record.tenant_id, record.key),
            self.config.default_resources,
        )
    }

    fn emit(&self, event: DirectoryEvent) {
        // No subscribers is fine.
        let _ = self.events.send(event);
    }

    // ----- reads ---------------------------------------------------------

    /// The agent `key`, whatever its tenant. Only for keys the caller
    /// already resolved within a tenant; prefer [`AgentDirectory::get_in`].
    pub fn get(&self, key: AgentKey) -> Option<AgentSpec> {
        self.read_cache().visible(key).cloned()
    }

    /// The agent `key` if it belongs to `tenant` (an agent of another
    /// tenant is reported like a missing one).
    pub fn get_in(&self, tenant: TenantId, key: AgentKey) -> Option<AgentSpec> {
        self.read_cache()
            .visible(key)
            .filter(|s| s.tenant_id == tenant)
            .cloned()
    }

    /// The agent with tenant-local id `slug` in `tenant`.
    pub fn by_slug(&self, tenant: TenantId, slug: &AgentId) -> Option<AgentSpec> {
        let cache = self.read_cache();
        let key = cache.slugs.get(&(tenant, slug.clone()))?;
        cache.visible(*key).cloned()
    }

    /// Every agent of every tenant, including disabled ones, sorted by
    /// tenant and slug (the scheduler walks all tenants' schedules).
    pub fn all(&self) -> Vec<AgentSpec> {
        let mut agents: Vec<AgentSpec> = self
            .read_cache()
            .agents
            .values()
            .filter(|e| !e.deleting)
            .map(|e| e.spec.clone())
            .collect();
        agents.sort_by(|a, b| (a.tenant_id, a.id.as_str()).cmp(&(b.tenant_id, b.id.as_str())));
        agents
    }

    /// The agents of `tenant`, including disabled ones, sorted by slug.
    pub fn list(&self, tenant: TenantId) -> Vec<AgentSpec> {
        let mut agents: Vec<AgentSpec> = self
            .read_cache()
            .agents
            .values()
            .filter(|e| !e.deleting && e.spec.tenant_id == tenant)
            .map(|e| e.spec.clone())
            .collect();
        agents.sort_by(|a, b| a.id.as_str().cmp(b.id.as_str()));
        agents
    }

    // ----- writes --------------------------------------------------------

    /// Creates an agent in `tenant` with a new key and its workspace.
    /// [`StoreError::SlugTaken`] if the slug is used in the tenant.
    pub async fn create(
        &self,
        tenant: TenantId,
        def: AgentDefinition,
    ) -> Result<AgentSpec, DirectoryError> {
        let _w = self.writes.lock().await;
        let store = self.store.tenant(tenant);
        let record = store.create_agent(def).await?;
        let spec = self.spec_of(&record);
        if let Err(e) = create_private_dir_all(&spec.workspace_dir) {
            // Do not leave an agent without a workspace behind.
            if let Err(undo) = store.delete_agent(record.key).await {
                tracing::error!(tenant = %tenant, agent = %record.key, error = %undo, "cannot undo agent creation");
            }
            return Err(DirectoryError::Workspace(e));
        }
        self.write_cache().insert(spec.clone());
        tracing::info!(tenant = %tenant, agent = %spec.key, slug = %spec.id, "agent created");
        self.emit(DirectoryEvent::Created {
            tenant_id: tenant,
            key: spec.key,
        });
        Ok(spec)
    }

    /// Replaces the definition of `tenant`'s agent `key`. `Ok(None)` if the
    /// tenant has no such agent (or it is being deleted).
    pub async fn update(
        &self,
        tenant: TenantId,
        key: AgentKey,
        def: AgentDefinition,
    ) -> Result<Option<AgentSpec>, DirectoryError> {
        let _w = self.writes.lock().await;
        if self.is_deleting(key) {
            return Ok(None);
        }
        let Some(record) = self.store.tenant(tenant).update_agent(key, def).await? else {
            return Ok(None);
        };
        Ok(Some(self.store_updated(&record)))
    }

    /// Adds `connector` to the connectors of `tenant`'s agent `key`, keeping
    /// every other field of the stored definition (drive-connector-onboarding
    /// D2). The stored definition is read and written under the directory's
    /// write lock. Returns the agent's spec and whether the connector was
    /// added (`false`: it was already enabled); `Ok(None)` if there is no
    /// such agent (or it is being deleted).
    pub async fn enable_connector(
        &self,
        tenant: TenantId,
        key: AgentKey,
        connector: &str,
    ) -> Result<Option<(AgentSpec, bool)>, DirectoryError> {
        let _w = self.writes.lock().await;
        if self.is_deleting(key) {
            return Ok(None);
        }
        let store = self.store.tenant(tenant);
        let Some(current) = store.agent_record(key).await? else {
            return Ok(None);
        };
        if current.definition.connectors.iter().any(|c| c == connector) {
            return Ok(Some((self.spec_of(&current), false)));
        }
        let mut def = current.definition;
        def.connectors.push(connector.to_owned());
        let Some(record) = store.update_agent(key, def).await? else {
            return Ok(None);
        };
        Ok(Some((self.store_updated(&record), true)))
    }

    /// Removes `connector` from the connectors of `tenant`'s agent `key`,
    /// keeping every other field (connectors-to-console D6: disconnecting in
    /// the console turns the connector off). Returns the agent's spec and
    /// whether the connector was removed (`false`: it was not enabled);
    /// `Ok(None)` if there is no such agent (or it is being deleted).
    pub async fn disable_connector(
        &self,
        tenant: TenantId,
        key: AgentKey,
        connector: &str,
    ) -> Result<Option<(AgentSpec, bool)>, DirectoryError> {
        let _w = self.writes.lock().await;
        if self.is_deleting(key) {
            return Ok(None);
        }
        let store = self.store.tenant(tenant);
        let Some(current) = store.agent_record(key).await? else {
            return Ok(None);
        };
        if !current.definition.connectors.iter().any(|c| c == connector) {
            return Ok(Some((self.spec_of(&current), false)));
        }
        let mut def = current.definition;
        def.connectors.retain(|c| c != connector);
        let Some(record) = store.update_agent(key, def).await? else {
            return Ok(None);
        };
        Ok(Some((self.store_updated(&record), true)))
    }

    /// Enables or disables `tenant`'s agent `key`. `Ok(false)` if there is
    /// no such agent.
    pub async fn set_disabled(
        &self,
        tenant: TenantId,
        key: AgentKey,
        disabled: bool,
    ) -> Result<bool, DirectoryError> {
        let _w = self.writes.lock().await;
        if self.is_deleting(key) {
            return Ok(false);
        }
        let store = self.store.tenant(tenant);
        if !store.set_agent_disabled(key, disabled).await? {
            return Ok(false);
        }
        match store.agent_record(key).await? {
            Some(record) => {
                self.store_updated(&record);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn store_updated(&self, record: &AgentRecord) -> AgentSpec {
        let spec = {
            let mut cache = self.write_cache();
            let spec = self.spec_of(record);
            cache.insert(spec.clone());
            spec
        };
        tracing::info!(tenant = %spec.tenant_id, agent = %spec.key, slug = %spec.id, disabled = spec.disabled, "agent updated");
        self.emit(DirectoryEvent::Updated {
            tenant_id: spec.tenant_id,
            key: spec.key,
        });
        spec
    }

    fn is_deleting(&self, key: AgentKey) -> bool {
        self.read_cache()
            .agents
            .get(&key)
            .is_some_and(|e| e.deleting)
    }

    fn set_deleting(&self, key: AgentKey, deleting: bool) {
        if let Some(e) = self.write_cache().agents.get_mut(&key) {
            e.deleting = deleting;
        }
    }

    /// Deletes `tenant`'s agent `key`: hides it, cancels and awaits its runs,
    /// deletes its data (usage and run records stay) and removes its
    /// directory and run traces. `Ok(false)`
    /// if the tenant has no such agent.
    pub async fn delete(&self, tenant: TenantId, key: AgentKey) -> Result<bool, DirectoryError> {
        let _w = self.writes.lock().await;
        let store = self.store.tenant(tenant);
        // `Some(owned by tenant)` when cached; the guard is released here.
        let cached_owner = self
            .read_cache()
            .agents
            .get(&key)
            .map(|e| e.spec.tenant_id == tenant);
        let cached = cached_owner.is_some();
        let owned = match cached_owner {
            Some(owned) => owned,
            None => store.agent_record(key).await?.is_some(),
        };
        if !owned {
            return Ok(false);
        }
        if cached {
            self.set_deleting(key, true);
        }
        if let Some(canceller) = self.canceller.get().and_then(Weak::upgrade) {
            let n = canceller.cancel_agent(tenant, key).await;
            if n > 0 {
                tracing::info!(tenant = %tenant, agent = %key, runs = n, "cancelled runs of deleted agent");
            }
        }
        let deleted = match store.delete_agent(key).await {
            Ok(deleted) => deleted,
            Err(e) => {
                self.set_deleting(key, false);
                return Err(e.into());
            }
        };
        self.write_cache().remove(key);
        remove_dir(&agent_dir(&self.config.data_dir, tenant, key));
        remove_dir(&agent_trace_dir(&self.config.data_dir, tenant, key));
        tracing::info!(tenant = %tenant, agent = %key, "agent deleted");
        self.emit(DirectoryEvent::Deleted {
            tenant_id: tenant,
            key,
        });
        Ok(deleted)
    }

    // ----- external changes ----------------------------------------------

    /// Re-reads `tenant`'s agent `key` from the store after it was changed
    /// outside this directory (a [`crate::TenantEvent::AgentChanged`]).
    /// A vanished agent is dropped from the cache (its files are left to
    /// whoever deleted it).
    pub async fn reload_agent(
        &self,
        tenant: TenantId,
        key: AgentKey,
    ) -> Result<(), DirectoryError> {
        let _w = self.writes.lock().await;
        match self.store.tenant(tenant).agent_record(key).await? {
            Some(record) => {
                let existed = self.read_cache().agents.contains_key(&key);
                let spec = {
                    let mut cache = self.write_cache();
                    let spec = self.spec_of(&record);
                    cache.insert(spec.clone());
                    spec
                };
                if let Err(e) = create_private_dir_all(&spec.workspace_dir) {
                    tracing::warn!(tenant = %tenant, agent = %key, error = %e, "cannot create agent workspace");
                }
                self.emit(if existed {
                    DirectoryEvent::Updated {
                        tenant_id: tenant,
                        key,
                    }
                } else {
                    DirectoryEvent::Created {
                        tenant_id: tenant,
                        key,
                    }
                });
            }
            None => {
                let removed = {
                    let mut cache = self.write_cache();
                    let ours = cache
                        .agents
                        .get(&key)
                        .is_some_and(|e| e.spec.tenant_id == tenant);
                    ours && cache.remove(key).is_some()
                };
                if removed {
                    self.emit(DirectoryEvent::Deleted {
                        tenant_id: tenant,
                        key,
                    });
                }
            }
        }
        Ok(())
    }

    /// Drops every agent of a deleted tenant from the cache, cancels their
    /// runs and removes the tenant's directory and run traces. Returns the
    /// dropped keys.
    pub async fn remove_tenant(&self, tenant: TenantId) -> Vec<AgentKey> {
        let _w = self.writes.lock().await;
        let keys: Vec<AgentKey> = {
            let mut cache = self.write_cache();
            let keys: Vec<AgentKey> = cache
                .agents
                .values()
                .filter(|e| e.spec.tenant_id == tenant)
                .map(|e| e.spec.key)
                .collect();
            for key in &keys {
                if let Some(e) = cache.agents.get_mut(key) {
                    e.deleting = true;
                }
            }
            keys
        };
        if let Some(canceller) = self.canceller.get().and_then(Weak::upgrade) {
            canceller.cancel_tenant(tenant).await;
        }
        {
            let mut cache = self.write_cache();
            for key in &keys {
                cache.remove(*key);
            }
        }
        remove_dir(&tenant_dir(&self.config.data_dir, tenant));
        remove_dir(&tenant_trace_dir(&self.config.data_dir, tenant));
        tracing::info!(tenant = %tenant, agents = keys.len(), "tenant removed from the agent directory");
        self.emit(DirectoryEvent::TenantRemoved { tenant_id: tenant });
        keys
    }
}

/// Removes `dir` recursively; a missing directory is fine, other failures
/// are logged.
fn remove_dir(dir: &Path) {
    match std::fs::remove_dir_all(dir) {
        Ok(()) => return,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            // An agent can leave directories it made unreadable or
            // unwritable (`chmod 000`) in its workspace. Runs are cancelled
            // before deletion, so restore owner access on every real
            // directory (never following symlinks) and try again.
            open_up_dirs(dir);
        }
        Err(e) => {
            tracing::warn!(dir = %dir.display(), error = %e, "cannot remove directory");
            return;
        }
    }
    if let Err(e) = std::fs::remove_dir_all(dir)
        && e.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(dir = %dir.display(), error = %e, "cannot remove directory");
    }
}

/// Give the owner rwx on `dir` and every real directory below it. Symlinks
/// are never followed: only entries whose own metadata says "directory" are
/// changed or descended into.
fn open_up_dirs(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = std::fs::symlink_metadata(dir) else {
        return;
    };
    if !meta.file_type().is_dir() {
        return;
    }
    let mode = meta.permissions().mode();
    if mode & 0o700 != 0o700 {
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode | 0o700));
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            open_up_dirs(&entry.path());
        }
    }
}

impl std::fmt::Debug for AgentDirectory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentDirectory")
            .field("data_dir", &self.config.data_dir)
            .field("agents", &self.read_cache().agents.len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remove_dir_handles_locked_subdirectories_without_following_links() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let outside = root.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("keep"), "x").unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o500)).unwrap();
        let ws = root.path().join("ws");
        std::fs::create_dir_all(ws.join("locked/inner")).unwrap();
        std::fs::write(ws.join("locked/inner/f"), "x").unwrap();
        std::os::unix::fs::symlink(&outside, ws.join("link")).unwrap();
        std::fs::set_permissions(
            ws.join("locked/inner"),
            std::fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        std::fs::set_permissions(ws.join("locked"), std::fs::Permissions::from_mode(0o500))
            .unwrap();
        remove_dir(&ws);
        assert!(!ws.exists());
        // The symlink target is untouched, mode included.
        let m = std::fs::metadata(&outside).unwrap().permissions().mode() & 0o777;
        assert_eq!(m, 0o500);
        assert!(outside.join("keep").exists());
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn layout_is_per_tenant_and_key() {
        let root = Path::new("/data");
        let t = TenantId::random();
        let k = AgentKey::random();
        assert_eq!(
            workspace_dir(root, t, k),
            root.join("tenants")
                .join(t.to_string())
                .join("agents")
                .join(k.to_string())
                .join("workspace")
        );
        assert!(workspace_dir(root, t, k).starts_with(agent_dir(root, t, k)));
        assert!(agent_dir(root, t, k).starts_with(tenant_dir(root, t)));
    }
}
