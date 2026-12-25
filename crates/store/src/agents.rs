//! Agent definitions of a tenant, and [`AgentStore`], the view of one
//! agent's own data.

use std::path::PathBuf;

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentKey, AgentSpec, ProgressDisplay, ResourceLimits, TenantId};
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde::de::DeserializeOwned;
use sqlx::sqlite::SqlitePool;

use crate::tenant::TenantStore;
use crate::{Result, StoreError, now, parse_agent_id, parse_agent_key, unique_violation_on};

/// The editable part of an agent definition.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentDefinition {
    /// Tenant-local id; unique within the tenant.
    pub slug: AgentId,
    pub name: String,
    pub model: String,
    pub effort: Effort,
    pub network: NetworkMode,
    pub instructions: String,
    pub connectors: Vec<String>,
    /// `None`: the platform default limits apply.
    pub resources: Option<ResourceLimits>,
    pub disabled: bool,
}

/// A stored agent definition.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentRecord {
    pub tenant_id: TenantId,
    pub key: AgentKey,
    pub definition: AgentDefinition,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl AgentRecord {
    pub fn slug(&self) -> &AgentId {
        &self.definition.slug
    }

    /// The runtime spec of this agent, with `workspace_dir` decided by the
    /// caller and `default_resources` used when no override is stored.
    pub fn to_spec(&self, workspace_dir: PathBuf, default_resources: ResourceLimits) -> AgentSpec {
        let d = &self.definition;
        AgentSpec {
            tenant_id: self.tenant_id,
            key: self.key,
            id: d.slug.clone(),
            name: d.name.clone(),
            instructions: d.instructions.clone(),
            connectors: d.connectors.clone(),
            resources: d.resources.unwrap_or(default_resources),
            workspace_dir,
            disabled: d.disabled,
            model: d.model.clone(),
            effort: d.effort,
            network: d.network,
        }
    }
}

/// An agent's two identities, e.g. the agent a channel was bound to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRef {
    pub key: AgentKey,
    pub slug: AgentId,
}

#[derive(sqlx::FromRow)]
struct AgentRow {
    agent_key: String,
    slug: String,
    name: String,
    model: String,
    effort: String,
    network: String,
    instructions: String,
    connectors: String,
    resources: Option<String>,
    disabled: bool,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

const AGENT_COLUMNS: &str = "agent_key, slug, name, model, effort, network, instructions, \
                             connectors, resources, disabled, created_at, updated_at";

/// A unit-like serde enum as its bare string (`"medium"` → `medium`).
fn enum_to_db<T: Serialize>(value: &T) -> Result<String> {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(s)) => Ok(s),
        _ => Err(StoreError::InvalidArgument("unserializable enum".into())),
    }
}

fn enum_from_db<T: DeserializeOwned>(what: &str, raw: String) -> Result<T> {
    serde_json::from_value(serde_json::Value::String(raw))
        .map_err(|e| StoreError::Corrupt(format!("invalid stored {what}: {e}")))
}

fn json_to_db<T: Serialize>(value: &T) -> Result<String> {
    serde_json::to_string(value).map_err(|e| StoreError::InvalidArgument(e.to_string()))
}

impl AgentRow {
    fn into_record(self, tenant_id: TenantId) -> Result<AgentRecord> {
        Ok(AgentRecord {
            tenant_id,
            key: parse_agent_key(&self.agent_key)?,
            definition: AgentDefinition {
                slug: parse_agent_id(self.slug)?,
                name: self.name,
                model: self.model,
                effort: enum_from_db("effort", self.effort)?,
                network: enum_from_db("network mode", self.network)?,
                instructions: self.instructions,
                connectors: serde_json::from_str(&self.connectors)
                    .map_err(|e| StoreError::Corrupt(format!("invalid connectors: {e}")))?,
                resources: self
                    .resources
                    .map(|r| {
                        serde_json::from_str(&r)
                            .map_err(|e| StoreError::Corrupt(format!("invalid resources: {e}")))
                    })
                    .transpose()?,
                disabled: self.disabled,
            },
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

/// Encoded columns of a definition, in `AGENT_COLUMNS` order after the key.
struct Encoded {
    effort: String,
    network: String,
    connectors: String,
    resources: Option<String>,
}

fn encode(def: &AgentDefinition) -> Result<Encoded> {
    Ok(Encoded {
        effort: enum_to_db(&def.effort)?,
        network: enum_to_db(&def.network)?,
        connectors: json_to_db(&def.connectors)?,
        resources: def.resources.as_ref().map(json_to_db).transpose()?,
    })
}

fn map_agent_write_error(e: sqlx::Error, slug: &AgentId) -> StoreError {
    if unique_violation_on(&e, "slug") {
        StoreError::SlugTaken(slug.clone())
    } else if crate::is_foreign_key_violation(&e) {
        StoreError::NotFound("tenant".into())
    } else if crate::is_unique_violation(&e) {
        StoreError::Conflict("agent key already in use".into())
    } else {
        e.into()
    }
}

impl TenantStore {
    /// Creates an agent with a new random key. [`StoreError::SlugTaken`] if
    /// the tenant already has an agent with this slug.
    pub async fn create_agent(&self, def: AgentDefinition) -> Result<AgentRecord> {
        self.insert_agent(AgentKey::random(), def).await
    }

    /// Inserts the agent. The tenant's first agent (none existed before)
    /// becomes its default agent unless one is set, in the same transaction.
    async fn insert_agent(&self, key: AgentKey, def: AgentDefinition) -> Result<AgentRecord> {
        let enc = encode(&def)?;
        let at = now();
        let mut tx = crate::begin_write(&self.pool).await?;
        sqlx::query(
            "INSERT INTO agents (agent_key, tenant_id, slug, name, model, effort, network,
                instructions, connectors, resources, disabled, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(key.to_string())
        .bind(&self.tid)
        .bind(def.slug.as_str())
        .bind(&def.name)
        .bind(&def.model)
        .bind(&enc.effort)
        .bind(&enc.network)
        .bind(&def.instructions)
        .bind(&enc.connectors)
        .bind(&enc.resources)
        .bind(def.disabled)
        .bind(at)
        .bind(at)
        .execute(&mut *tx)
        .await
        .map_err(|e| map_agent_write_error(e, &def.slug))?;
        sqlx::query(
            "UPDATE tenants SET default_agent_key = ?
             WHERE id = ? AND default_agent_key IS NULL
               AND (SELECT COUNT(*) FROM agents WHERE tenant_id = ?) = 1",
        )
        .bind(key.to_string())
        .bind(&self.tid)
        .bind(&self.tid)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(AgentRecord {
            tenant_id: self.tenant_id(),
            key,
            definition: def,
            created_at: at,
            updated_at: at,
        })
    }

    /// Replaces the definition of this tenant's agent `key`. Returns `None`
    /// if the tenant has no such agent; [`StoreError::SlugTaken`] if the new
    /// slug is used by another agent of the tenant.
    pub async fn update_agent(
        &self,
        key: AgentKey,
        def: AgentDefinition,
    ) -> Result<Option<AgentRecord>> {
        let enc = encode(&def)?;
        let done = sqlx::query(
            "UPDATE agents SET slug = ?, name = ?, model = ?, effort = ?, network = ?,
                instructions = ?, connectors = ?, resources = ?, disabled = ?, updated_at = ?
             WHERE tenant_id = ? AND agent_key = ?",
        )
        .bind(def.slug.as_str())
        .bind(&def.name)
        .bind(&def.model)
        .bind(&enc.effort)
        .bind(&enc.network)
        .bind(&def.instructions)
        .bind(&enc.connectors)
        .bind(&enc.resources)
        .bind(def.disabled)
        .bind(now())
        .bind(&self.tid)
        .bind(key.to_string())
        .execute(&self.pool)
        .await
        .map_err(|e| map_agent_write_error(e, &def.slug))?;
        if done.rows_affected() == 0 {
            return Ok(None);
        }
        self.agent_record(key).await
    }

    /// Creates the agent `key` or replaces its definition (configuration
    /// file agents, whose key is derived from the slug).
    pub async fn upsert_agent(&self, key: AgentKey, def: AgentDefinition) -> Result<AgentRecord> {
        match self.update_agent(key, def.clone()).await? {
            Some(record) => Ok(record),
            None => match self.insert_agent(key, def.clone()).await {
                // Lost a race with a concurrent creator: update theirs.
                Err(StoreError::Conflict(_)) => self
                    .update_agent(key, def)
                    .await?
                    .ok_or_else(|| StoreError::Conflict("agent key already in use".into())),
                other => other,
            },
        }
    }

    /// Enables or disables an agent. Returns false if there is no such agent.
    pub async fn set_agent_disabled(&self, key: AgentKey, disabled: bool) -> Result<bool> {
        let done = sqlx::query(
            "UPDATE agents SET disabled = ?, updated_at = ? WHERE tenant_id = ? AND agent_key = ?",
        )
        .bind(disabled)
        .bind(now())
        .bind(&self.tid)
        .bind(key.to_string())
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Whether runs of this tenant's agent `key` get the schedule tools
    /// (agent-schedules design D4; on by default). `None` if there is no
    /// such agent.
    pub async fn schedule_tools_enabled(&self, key: AgentKey) -> Result<Option<bool>> {
        Ok(sqlx::query_scalar(
            "SELECT schedule_tools_enabled FROM agents WHERE tenant_id = ? AND agent_key = ?",
        )
        .bind(&self.tid)
        .bind(key.to_string())
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Turns the schedule tools of this tenant's agent `key` on or off.
    /// Returns false if there is no such agent.
    pub async fn set_schedule_tools_enabled(&self, key: AgentKey, enabled: bool) -> Result<bool> {
        let done = sqlx::query(
            "UPDATE agents SET schedule_tools_enabled = ?, updated_at = ?
             WHERE tenant_id = ? AND agent_key = ?",
        )
        .bind(enabled)
        .bind(now())
        .bind(&self.tid)
        .bind(key.to_string())
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Whether this tenant's agent `key` has image generation turned on
    /// (image-generation; off by default). `None` if there is no such agent.
    pub async fn image_generation_enabled(&self, key: AgentKey) -> Result<Option<bool>> {
        Ok(sqlx::query_scalar(
            "SELECT image_generation_enabled FROM agents WHERE tenant_id = ? AND agent_key = ?",
        )
        .bind(&self.tid)
        .bind(key.to_string())
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Turns image generation of this tenant's agent `key` on or off.
    /// Returns false if there is no such agent.
    pub async fn set_image_generation_enabled(&self, key: AgentKey, enabled: bool) -> Result<bool> {
        let done = sqlx::query(
            "UPDATE agents SET image_generation_enabled = ?, updated_at = ?
             WHERE tenant_id = ? AND agent_key = ?",
        )
        .bind(enabled)
        .bind(now())
        .bind(&self.tid)
        .bind(key.to_string())
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Whether files this tenant's agent `key` creates in Drive are shared
    /// by link by default (gdrive-share-link D4; on by default). `None` if
    /// there is no such agent.
    pub async fn drive_link_sharing_default(&self, key: AgentKey) -> Result<Option<bool>> {
        Ok(sqlx::query_scalar(
            "SELECT drive_link_sharing_default FROM agents WHERE tenant_id = ? AND agent_key = ?",
        )
        .bind(&self.tid)
        .bind(key.to_string())
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Turns the Drive link-sharing default of this tenant's agent `key` on
    /// or off. Returns false if there is no such agent.
    pub async fn set_drive_link_sharing_default(
        &self,
        key: AgentKey,
        enabled: bool,
    ) -> Result<bool> {
        let done = sqlx::query(
            "UPDATE agents SET drive_link_sharing_default = ?, updated_at = ?
             WHERE tenant_id = ? AND agent_key = ?",
        )
        .bind(enabled)
        .bind(now())
        .bind(&self.tid)
        .bind(key.to_string())
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Whether chat runs of this tenant's agent `key` may change skills
    /// ("allow skill edits in chat": the skill write, history and revert
    /// tools; skill-direct-apply, on by default). Stored in the
    /// `skill_proposals_enabled` column, kept under its old name for
    /// rollback (design D8). `None` if there is no such agent.
    pub async fn chat_skill_edits_enabled(&self, key: AgentKey) -> Result<Option<bool>> {
        Ok(sqlx::query_scalar(
            "SELECT skill_proposals_enabled FROM agents WHERE tenant_id = ? AND agent_key = ?",
        )
        .bind(&self.tid)
        .bind(key.to_string())
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Turns skill edits in chat of this tenant's agent `key` on or off.
    /// Existing skills are unaffected. Returns false if there is no such
    /// agent.
    pub async fn set_chat_skill_edits_enabled(&self, key: AgentKey, enabled: bool) -> Result<bool> {
        let done = sqlx::query(
            "UPDATE agents SET skill_proposals_enabled = ?, updated_at = ?
             WHERE tenant_id = ? AND agent_key = ?",
        )
        .bind(enabled)
        .bind(now())
        .bind(&self.tid)
        .bind(key.to_string())
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// How this tenant's agent `key` shows the progress message of a chat
    /// run (discord-progress-feedback design D6; `delete` by default).
    /// `None` if there is no such agent.
    pub async fn progress_display(&self, key: AgentKey) -> Result<Option<ProgressDisplay>> {
        let raw: Option<String> = sqlx::query_scalar(
            "SELECT progress_display FROM agents WHERE tenant_id = ? AND agent_key = ?",
        )
        .bind(&self.tid)
        .bind(key.to_string())
        .fetch_optional(&self.pool)
        .await?;
        // The CHECK constraint keeps stored values parseable; fall back to
        // the default rather than failing a run on a corrupt row.
        Ok(raw.map(|s| s.parse().unwrap_or_default()))
    }

    /// Sets the progress display of this tenant's agent `key`. Returns false
    /// if there is no such agent.
    pub async fn set_progress_display(
        &self,
        key: AgentKey,
        value: ProgressDisplay,
    ) -> Result<bool> {
        let done = sqlx::query(
            "UPDATE agents SET progress_display = ?, updated_at = ?
             WHERE tenant_id = ? AND agent_key = ?",
        )
        .bind(value.as_str())
        .bind(now())
        .bind(&self.tid)
        .bind(key.to_string())
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    pub async fn agent_record(&self, key: AgentKey) -> Result<Option<AgentRecord>> {
        let sql =
            format!("SELECT {AGENT_COLUMNS} FROM agents WHERE tenant_id = ? AND agent_key = ?");
        sqlx::query_as::<_, AgentRow>(sqlx::AssertSqlSafe(sql))
            .bind(&self.tid)
            .bind(key.to_string())
            .fetch_optional(&self.pool)
            .await?
            .map(|r| r.into_record(self.tenant_id()))
            .transpose()
    }

    pub async fn agent_record_by_slug(&self, slug: &AgentId) -> Result<Option<AgentRecord>> {
        let sql = format!("SELECT {AGENT_COLUMNS} FROM agents WHERE tenant_id = ? AND slug = ?");
        sqlx::query_as::<_, AgentRow>(sqlx::AssertSqlSafe(sql))
            .bind(&self.tid)
            .bind(slug.as_str())
            .fetch_optional(&self.pool)
            .await?
            .map(|r| r.into_record(self.tenant_id()))
            .transpose()
    }

    /// The tenant's agents, sorted by slug.
    pub async fn list_agents(&self) -> Result<Vec<AgentRecord>> {
        let sql = format!("SELECT {AGENT_COLUMNS} FROM agents WHERE tenant_id = ? ORDER BY slug");
        sqlx::query_as::<_, AgentRow>(sqlx::AssertSqlSafe(sql))
            .bind(&self.tid)
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(|r| r.into_record(self.tenant_id()))
            .collect()
    }

    /// Deletes the agent and everything it owns (bindings, schedules and
    /// runs, conversations and messages, Drive credential and files, skills,
    /// skill revisions and skill proposals).
    /// Usage records are kept. Returns false if the tenant has no such
    /// agent. Removing its directory and containers is the caller's job.
    /// If it was the tenant's default agent, that setting is cleared
    /// in the same transaction.
    pub async fn delete_agent(&self, key: AgentKey) -> Result<bool> {
        let mut tx = crate::begin_write(&self.pool).await?;
        sqlx::query(
            "UPDATE tenants SET default_agent_key = NULL WHERE id = ? AND default_agent_key = ?",
        )
        .bind(&self.tid)
        .bind(key.to_string())
        .execute(&mut *tx)
        .await?;
        let done = sqlx::query("DELETE FROM agents WHERE tenant_id = ? AND agent_key = ?")
            .bind(&self.tid)
            .bind(key.to_string())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(done.rows_affected() > 0)
    }

    /// The data of this tenant's agent `key`. [`StoreError::NotFound`] if the
    /// agent does not exist **or belongs to another tenant** (the two cases
    /// are indistinguishable).
    pub async fn agent(&self, key: AgentKey) -> Result<AgentStore> {
        let slug: Option<String> =
            sqlx::query_scalar("SELECT slug FROM agents WHERE tenant_id = ? AND agent_key = ?")
                .bind(&self.tid)
                .bind(key.to_string())
                .fetch_optional(&self.pool)
                .await?;
        match slug {
            Some(slug) => Ok(AgentStore::new(self, key, parse_agent_id(slug)?)),
            None => Err(StoreError::NotFound(format!("agent {key}"))),
        }
    }

    /// Like [`TenantStore::agent`], by tenant-local slug.
    pub async fn agent_by_slug(&self, slug: &AgentId) -> Result<AgentStore> {
        let key: Option<String> =
            sqlx::query_scalar("SELECT agent_key FROM agents WHERE tenant_id = ? AND slug = ?")
                .bind(&self.tid)
                .bind(slug.as_str())
                .fetch_optional(&self.pool)
                .await?;
        match key {
            Some(key) => Ok(AgentStore::new(self, parse_agent_key(&key)?, slug.clone())),
            None => Err(StoreError::NotFound(format!("agent {slug}"))),
        }
    }
}

/// The data of one agent of one tenant: conversations, messages, Drive
/// credential and files. Obtained only through [`TenantStore::agent`] (or
/// [`TenantStore::agent_by_slug`]), which verified that the agent belongs
/// to the tenant. Every statement filters on both `tenant_id` and
/// `agent_key`.
#[derive(Debug, Clone)]
pub struct AgentStore {
    pub(crate) pool: SqlitePool,
    tenant_id: TenantId,
    key: AgentKey,
    slug: AgentId,
    pub(crate) tid: String,
    pub(crate) akey: String,
}

impl AgentStore {
    fn new(tenant: &TenantStore, key: AgentKey, slug: AgentId) -> Self {
        Self {
            pool: tenant.pool.clone(),
            tenant_id: tenant.tenant_id(),
            key,
            slug,
            tid: tenant.tid.clone(),
            akey: key.to_string(),
        }
    }

    pub fn tenant_id(&self) -> TenantId {
        self.tenant_id
    }

    pub fn key(&self) -> AgentKey {
        self.key
    }

    /// The slug at the time this view was created.
    pub fn slug(&self) -> &AgentId {
        &self.slug
    }
}
