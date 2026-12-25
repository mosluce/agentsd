//! Agent skills (agent-skills design D1, D6; skill-direct-apply D2): named
//! rules and procedures an agent applies in every one of its conversations
//! and scheduled runs.
//!
//! A skill belongs to one agent of one tenant. Names are unique per agent
//! ignoring case and surrounding whitespace (the stored `name_key`). Every
//! change (create, update, delete, restore) is made by a tenant member,
//! from the console or from a chat, and writes a [`SkillRevision`] in the
//! same transaction (see [`crate::skill_revisions`]), so a skill never
//! changes without a record.
//!
//! Limits are enforced here so every path (console, chat tool, restore)
//! applies the same rules; [`SkillError`] has a stable variant per broken
//! rule for the tool layer and console to turn into messages.

use std::fmt;
use std::str::FromStr;

use agents_core::{AgentKey, TenantId};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::SqliteConnection;
use uuid::Uuid;

use crate::skill_revisions::{
    NewRevision, SkillChangeActor, SkillRevision, SkillRevisionAction, SkillRevisionId,
    insert_revision, revision_by_id,
};
use crate::tenant::TenantStore;
use crate::{Result, StoreError, parse_agent_key, ts};

/// Most skills one agent may have.
pub const MAX_SKILLS_PER_AGENT: u32 = 20;
/// Most characters (Unicode scalar values) of a skill name.
pub const MAX_SKILL_NAME_CHARS: usize = 40;
/// Most characters of a skill description.
pub const MAX_SKILL_DESCRIPTION_CHARS: usize = 200;
/// Most characters of a skill body.
pub const MAX_SKILL_BODY_CHARS: usize = 8000;
/// Most characters of the triggering message kept with a chat revision.
pub const MAX_SKILL_SOURCE_EXCERPT_CHARS: usize = 200;
/// Most revisions kept per skill; writing one more deletes the oldest
/// (skill-direct-apply D2).
pub const MAX_SKILL_REVISIONS_PER_SKILL: u32 = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, sqlx::Type, Serialize, Deserialize)]
#[sqlx(transparent)]
#[serde(transparent)]
pub struct SkillId(pub Uuid);

impl fmt::Display for SkillId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for SkillId {
    type Err = uuid::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.trim().parse().map(Self)
    }
}

/// Why a skill write or restore was refused. Each variant is one rule, so
/// callers can map it to a message in the right language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
pub enum SkillError {
    #[error("the skill name is empty")]
    NameEmpty,
    #[error("the skill name is longer than {} characters", MAX_SKILL_NAME_CHARS)]
    NameTooLong,
    #[error("the skill name must be a single line")]
    NameHasNewline,
    #[error("the skill description is empty")]
    DescriptionEmpty,
    #[error(
        "the skill description is longer than {} characters",
        MAX_SKILL_DESCRIPTION_CHARS
    )]
    DescriptionTooLong,
    #[error("the skill description must be a single line")]
    DescriptionHasNewline,
    #[error("the skill content is empty")]
    BodyEmpty,
    #[error("the skill content is longer than {} characters", MAX_SKILL_BODY_CHARS)]
    BodyTooLong,
    /// Another skill of the agent has this name (ignoring case).
    #[error("the agent already has a skill with this name")]
    DuplicateName,
    /// The agent has [`MAX_SKILLS_PER_AGENT`] skills.
    #[error("the agent already has the maximum of {} skills", MAX_SKILLS_PER_AGENT)]
    TooManySkills,
    /// The agent has no skill with this name or id.
    #[error("the agent has no such skill")]
    NotFound,
    /// The agent has no revision with this id.
    #[error("the agent has no such skill revision")]
    RevisionNotFound,
    /// A restore named a `delete` revision, which has no content to
    /// restore.
    #[error("a deletion cannot be restored; pick a revision with content")]
    RestoreOfDelete,
}

impl SkillError {
    /// Stable snake_case code, e.g. `name_too_long`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NameEmpty => "name_empty",
            Self::NameTooLong => "name_too_long",
            Self::NameHasNewline => "name_has_newline",
            Self::DescriptionEmpty => "description_empty",
            Self::DescriptionTooLong => "description_too_long",
            Self::DescriptionHasNewline => "description_has_newline",
            Self::BodyEmpty => "body_empty",
            Self::BodyTooLong => "body_too_long",
            Self::DuplicateName => "duplicate_name",
            Self::TooManySkills => "too_many_skills",
            Self::NotFound => "not_found",
            Self::RevisionNotFound => "revision_not_found",
            Self::RestoreOfDelete => "restore_of_delete",
        }
    }
}

/// The editable content of a skill.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SkillDraft {
    pub name: String,
    /// When to use the skill (shown in the system prompt index).
    pub description: String,
    pub body: String,
}

impl SkillDraft {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        body: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            body: body.into(),
        }
    }

    /// The normalized name used for uniqueness and lookups.
    pub fn name_key(&self) -> String {
        skill_name_key(&self.name)
    }
}

/// Normalized form of a skill name: trimmed and lowercase. Two names with
/// the same key are the same skill.
pub fn skill_name_key(name: &str) -> String {
    name.trim().to_lowercase()
}

fn has_newline(s: &str) -> bool {
    s.contains(['\n', '\r'])
}

/// Checks `draft` against the skill limits and returns it normalized (name
/// and description trimmed; the body as given). Lengths count Unicode
/// scalar values after trimming.
pub fn validate_skill_draft(draft: &SkillDraft) -> Result<SkillDraft, SkillError> {
    let name = draft.name.trim();
    if name.is_empty() {
        return Err(SkillError::NameEmpty);
    }
    if has_newline(name) {
        return Err(SkillError::NameHasNewline);
    }
    if name.chars().count() > MAX_SKILL_NAME_CHARS {
        return Err(SkillError::NameTooLong);
    }
    let description = draft.description.trim();
    if description.is_empty() {
        return Err(SkillError::DescriptionEmpty);
    }
    if has_newline(description) {
        return Err(SkillError::DescriptionHasNewline);
    }
    if description.chars().count() > MAX_SKILL_DESCRIPTION_CHARS {
        return Err(SkillError::DescriptionTooLong);
    }
    if draft.body.trim().is_empty() {
        return Err(SkillError::BodyEmpty);
    }
    if draft.body.chars().count() > MAX_SKILL_BODY_CHARS {
        return Err(SkillError::BodyTooLong);
    }
    Ok(SkillDraft {
        name: name.to_owned(),
        description: description.to_owned(),
        body: draft.body.clone(),
    })
}

/// A skill in effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub id: SkillId,
    pub tenant_id: TenantId,
    pub agent_key: AgentKey,
    pub name: String,
    pub description: String,
    pub body: String,
    /// Discord user id of whoever last changed it.
    pub updated_by: String,
    pub updated_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
}

impl Skill {
    pub fn name_key(&self) -> String {
        skill_name_key(&self.name)
    }

    /// Its content as a draft (e.g. to prefill an edit form).
    pub fn draft(&self) -> SkillDraft {
        SkillDraft::new(&self.name, &self.description, &self.body)
    }
}

/// One line of the system prompt's skill index.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SkillIndexEntry {
    pub name: String,
    pub description: String,
}

#[derive(sqlx::FromRow)]
pub(crate) struct SkillRow {
    id: SkillId,
    agent_key: String,
    name: String,
    description: String,
    body: String,
    updated_by: String,
    updated_at: DateTime<Utc>,
    created_at: DateTime<Utc>,
}

const SKILL_COLUMNS: &str =
    "id, agent_key, name, description, body, updated_by, updated_at, created_at";

impl SkillRow {
    fn into_skill(self, tenant_id: TenantId) -> Result<Skill> {
        Ok(Skill {
            id: self.id,
            tenant_id,
            agent_key: parse_agent_key(&self.agent_key)?,
            name: self.name,
            description: self.description,
            body: self.body,
            updated_by: self.updated_by,
            updated_at: self.updated_at,
            created_at: self.created_at,
        })
    }
}

/// The agent's skill whose name key is `name_key`.
async fn skill_by_key(
    conn: &mut SqliteConnection,
    tid: &str,
    tenant_id: TenantId,
    akey: &str,
    name_key: &str,
) -> Result<Option<Skill>> {
    let sql = format!(
        "SELECT {SKILL_COLUMNS} FROM agent_skills
         WHERE tenant_id = ? AND agent_key = ? AND name_key = ?"
    );
    sqlx::query_as::<_, SkillRow>(sqlx::AssertSqlSafe(sql))
        .bind(tid)
        .bind(akey)
        .bind(name_key)
        .fetch_optional(&mut *conn)
        .await?
        .map(|r| r.into_skill(tenant_id))
        .transpose()
}

async fn skill_by_id(
    conn: &mut SqliteConnection,
    tid: &str,
    tenant_id: TenantId,
    akey: &str,
    id: SkillId,
) -> Result<Option<Skill>> {
    let sql = format!(
        "SELECT {SKILL_COLUMNS} FROM agent_skills WHERE tenant_id = ? AND agent_key = ? AND id = ?"
    );
    sqlx::query_as::<_, SkillRow>(sqlx::AssertSqlSafe(sql))
        .bind(tid)
        .bind(akey)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
        .map(|r| r.into_skill(tenant_id))
        .transpose()
}

async fn count_skills(conn: &mut SqliteConnection, tid: &str, akey: &str) -> Result<u32> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM agent_skills WHERE tenant_id = ? AND agent_key = ?",
    )
    .bind(tid)
    .bind(akey)
    .fetch_one(&mut *conn)
    .await?;
    Ok(u32::try_from(n.max(0)).unwrap_or(u32::MAX))
}

/// Whether another skill of the agent (not `except`) uses `name_key`.
async fn name_taken(
    conn: &mut SqliteConnection,
    tid: &str,
    akey: &str,
    name_key: &str,
    except: Option<SkillId>,
) -> Result<bool> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM agent_skills
         WHERE tenant_id = ? AND agent_key = ? AND name_key = ? AND (? IS NULL OR id <> ?)",
    )
    .bind(tid)
    .bind(akey)
    .bind(name_key)
    .bind(except)
    .bind(except)
    .fetch_one(&mut *conn)
    .await?;
    Ok(n > 0)
}

/// Inserts a validated draft as skill `id`. The caller checked the name and
/// the limit in the same transaction; a unique violation still maps to
/// `DuplicateName`.
#[allow(clippy::too_many_arguments)]
async fn insert_skill(
    conn: &mut SqliteConnection,
    tid: &str,
    tenant_id: TenantId,
    agent: AgentKey,
    id: SkillId,
    draft: &SkillDraft,
    by: &str,
    now: DateTime<Utc>,
) -> Result<Result<Skill, SkillError>> {
    let now = ts(now);
    let done = sqlx::query(
        "INSERT INTO agent_skills (id, tenant_id, agent_key, name, name_key, description, body,
            updated_by, updated_at, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(tid)
    .bind(agent.to_string())
    .bind(&draft.name)
    .bind(draft.name_key())
    .bind(&draft.description)
    .bind(&draft.body)
    .bind(by)
    .bind(now)
    .bind(now)
    .execute(&mut *conn)
    .await;
    match done {
        Ok(_) => {}
        Err(e) if crate::is_unique_violation(&e) => return Ok(Err(SkillError::DuplicateName)),
        Err(e) if crate::is_foreign_key_violation(&e) => {
            return Err(StoreError::NotFound(format!("agent {agent}")));
        }
        Err(e) => return Err(e.into()),
    }
    Ok(Ok(Skill {
        id,
        tenant_id,
        agent_key: agent,
        name: draft.name.clone(),
        description: draft.description.clone(),
        body: draft.body.clone(),
        updated_by: by.to_owned(),
        updated_at: now,
        created_at: now,
    }))
}

/// Replaces the content of skill `id` with a validated draft. `Ok(false)`
/// if there is no such skill of the agent.
async fn update_skill_row(
    conn: &mut SqliteConnection,
    tid: &str,
    akey: &str,
    id: SkillId,
    draft: &SkillDraft,
    by: &str,
    now: DateTime<Utc>,
) -> Result<Result<bool, SkillError>> {
    let done = sqlx::query(
        "UPDATE agent_skills SET name = ?, name_key = ?, description = ?, body = ?,
            updated_by = ?, updated_at = ?
         WHERE tenant_id = ? AND agent_key = ? AND id = ?",
    )
    .bind(&draft.name)
    .bind(draft.name_key())
    .bind(&draft.description)
    .bind(&draft.body)
    .bind(by)
    .bind(ts(now))
    .bind(tid)
    .bind(akey)
    .bind(id)
    .execute(&mut *conn)
    .await;
    match done {
        Ok(d) => Ok(Ok(d.rows_affected() > 0)),
        Err(e) if crate::is_unique_violation(&e) => Ok(Err(SkillError::DuplicateName)),
        Err(e) => Err(e.into()),
    }
}

async fn delete_skill_row(
    conn: &mut SqliteConnection,
    tid: &str,
    akey: &str,
    id: SkillId,
) -> Result<bool> {
    Ok(
        sqlx::query("DELETE FROM agent_skills WHERE tenant_id = ? AND agent_key = ? AND id = ?")
            .bind(tid)
            .bind(akey)
            .bind(id)
            .execute(&mut *conn)
            .await?
            .rows_affected()
            > 0,
    )
}

/// A skill change that was applied, with the revision it wrote
/// (skill-direct-apply D2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillWrite {
    /// The skill after the change; for a delete, the skill as it was just
    /// before it was deleted.
    pub skill: Skill,
    /// The revision recorded in the same transaction.
    pub revision: SkillRevision,
}

/// Records the revision of a change made in `conn`'s transaction and trims
/// the skill's history (skill-direct-apply D2).
#[allow(clippy::too_many_arguments)]
async fn record(
    conn: &mut SqliteConnection,
    store: &TenantStore,
    agent: AgentKey,
    skill_id: SkillId,
    action: SkillRevisionAction,
    before: Option<SkillDraft>,
    after: Option<SkillDraft>,
    restored_from: Option<SkillRevisionId>,
    actor: &SkillChangeActor,
    now: DateTime<Utc>,
) -> Result<SkillRevision> {
    insert_revision(
        conn,
        NewRevision {
            tid: &store.tid,
            tenant_id: store.tenant_id(),
            agent,
            skill_id,
            action,
            before,
            after,
            restored_from,
            actor,
            at: ts(now),
        },
    )
    .await
}

impl TenantStore {
    /// Every skill of this tenant's agent `agent` with its content, ordered
    /// by name (ignoring case). Empty for an unknown agent or one of
    /// another tenant.
    pub async fn skills(&self, agent: AgentKey) -> Result<Vec<Skill>> {
        let sql = format!(
            "SELECT {SKILL_COLUMNS} FROM agent_skills WHERE tenant_id = ? AND agent_key = ?
             ORDER BY name_key"
        );
        sqlx::query_as::<_, SkillRow>(sqlx::AssertSqlSafe(sql))
            .bind(&self.tid)
            .bind(agent.to_string())
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(|r| r.into_skill(self.tenant_id()))
            .collect()
    }

    /// Name and description of each skill of `agent`, ordered by name key
    /// (the system prompt index, agent-skills design D2).
    pub async fn skill_index(&self, agent: AgentKey) -> Result<Vec<SkillIndexEntry>> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT name, description FROM agent_skills WHERE tenant_id = ? AND agent_key = ?
             ORDER BY name_key",
        )
        .bind(&self.tid)
        .bind(agent.to_string())
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(name, description)| SkillIndexEntry { name, description })
            .collect())
    }

    /// The skill of `agent` named `name` (ignoring case and surrounding
    /// whitespace).
    pub async fn skill_by_name(&self, agent: AgentKey, name: &str) -> Result<Option<Skill>> {
        let mut conn = self.pool.acquire().await?;
        skill_by_key(
            &mut conn,
            &self.tid,
            self.tenant_id(),
            &agent.to_string(),
            &skill_name_key(name),
        )
        .await
    }

    /// The skill `id` of `agent`. `None` if it belongs to another agent or
    /// tenant.
    pub async fn skill(&self, agent: AgentKey, id: SkillId) -> Result<Option<Skill>> {
        let mut conn = self.pool.acquire().await?;
        skill_by_id(
            &mut conn,
            &self.tid,
            self.tenant_id(),
            &agent.to_string(),
            id,
        )
        .await
    }

    /// Adds a skill to `agent` on behalf of `actor`, after validating
    /// `draft` and checking the name and [`MAX_SKILLS_PER_AGENT`], and
    /// records a `create` revision in the same transaction.
    /// [`StoreError::NotFound`] if the tenant has no such agent.
    pub async fn create_skill(
        &self,
        agent: AgentKey,
        draft: &SkillDraft,
        actor: &SkillChangeActor,
        now: DateTime<Utc>,
    ) -> Result<Result<SkillWrite, SkillError>> {
        let draft = match validate_skill_draft(draft) {
            Ok(d) => d,
            Err(e) => return Ok(Err(e)),
        };
        let akey = agent.to_string();
        let mut tx = crate::begin_write(&self.pool).await?;
        if name_taken(&mut tx, &self.tid, &akey, &draft.name_key(), None).await? {
            return Ok(Err(SkillError::DuplicateName));
        }
        if count_skills(&mut tx, &self.tid, &akey).await? >= MAX_SKILLS_PER_AGENT {
            return Ok(Err(SkillError::TooManySkills));
        }
        let id = SkillId(Uuid::new_v4());
        let skill = match insert_skill(
            &mut tx,
            &self.tid,
            self.tenant_id(),
            agent,
            id,
            &draft,
            &actor.id,
            now,
        )
        .await?
        {
            Ok(s) => s,
            Err(e) => return Ok(Err(e)),
        };
        let revision = record(
            &mut tx,
            self,
            agent,
            id,
            SkillRevisionAction::Create,
            None,
            Some(draft),
            None,
            actor,
            now,
        )
        .await?;
        tx.commit().await?;
        Ok(Ok(SkillWrite { skill, revision }))
    }

    /// Replaces the content of skill `id` of `agent` (it may be renamed) on
    /// behalf of `actor` and records an `update` revision in the same
    /// transaction. [`SkillError::NotFound`] if the agent has no such skill.
    pub async fn update_skill(
        &self,
        agent: AgentKey,
        id: SkillId,
        draft: &SkillDraft,
        actor: &SkillChangeActor,
        now: DateTime<Utc>,
    ) -> Result<Result<SkillWrite, SkillError>> {
        let draft = match validate_skill_draft(draft) {
            Ok(d) => d,
            Err(e) => return Ok(Err(e)),
        };
        let akey = agent.to_string();
        let mut tx = crate::begin_write(&self.pool).await?;
        let Some(before) = skill_by_id(&mut tx, &self.tid, self.tenant_id(), &akey, id).await?
        else {
            return Ok(Err(SkillError::NotFound));
        };
        if name_taken(&mut tx, &self.tid, &akey, &draft.name_key(), Some(id)).await? {
            return Ok(Err(SkillError::DuplicateName));
        }
        match update_skill_row(&mut tx, &self.tid, &akey, id, &draft, &actor.id, now).await? {
            Ok(true) => {}
            Ok(false) => return Ok(Err(SkillError::NotFound)),
            Err(e) => return Ok(Err(e)),
        }
        let skill = skill_by_id(&mut tx, &self.tid, self.tenant_id(), &akey, id)
            .await?
            .ok_or_else(|| StoreError::Corrupt("updated skill vanished".into()))?;
        let revision = record(
            &mut tx,
            self,
            agent,
            id,
            SkillRevisionAction::Update,
            Some(before.draft()),
            Some(draft),
            None,
            actor,
            now,
        )
        .await?;
        tx.commit().await?;
        Ok(Ok(SkillWrite { skill, revision }))
    }

    /// Deletes skill `id` of `agent` on behalf of `actor` and records a
    /// `delete` revision in the same transaction; the returned skill is the
    /// one deleted. The skill's history is kept.
    /// [`SkillError::NotFound`] if the agent has no such skill.
    pub async fn delete_skill(
        &self,
        agent: AgentKey,
        id: SkillId,
        actor: &SkillChangeActor,
        now: DateTime<Utc>,
    ) -> Result<Result<SkillWrite, SkillError>> {
        let akey = agent.to_string();
        let mut tx = crate::begin_write(&self.pool).await?;
        let Some(skill) = skill_by_id(&mut tx, &self.tid, self.tenant_id(), &akey, id).await?
        else {
            return Ok(Err(SkillError::NotFound));
        };
        delete_skill_row(&mut tx, &self.tid, &akey, id).await?;
        let revision = record(
            &mut tx,
            self,
            agent,
            id,
            SkillRevisionAction::Delete,
            Some(skill.draft()),
            None,
            None,
            actor,
            now,
        )
        .await?;
        tx.commit().await?;
        Ok(Ok(SkillWrite { skill, revision }))
    }

    /// Restores the content of revision `revision` of `agent` on behalf of
    /// `actor` (skill-direct-apply D2) and records a `restore` revision
    /// pointing at it, in one transaction. Existing revisions are never
    /// changed.
    ///
    /// * The revision must have content: [`SkillError::RestoreOfDelete`]
    ///   for a `delete` revision, [`SkillError::RevisionNotFound`] if the
    ///   agent has no such revision (also for one of another agent or
    ///   tenant).
    /// * If the skill exists, its content is replaced (update semantics;
    ///   [`SkillError::DuplicateName`] if another skill has the name).
    /// * If it was deleted, it is re-created under its original id so its
    ///   history continues; [`SkillError::DuplicateName`] if another skill
    ///   has the name now, [`SkillError::TooManySkills`] if the agent is
    ///   full.
    /// * The content is validated against the current limits.
    pub async fn restore_skill(
        &self,
        agent: AgentKey,
        revision: SkillRevisionId,
        actor: &SkillChangeActor,
        now: DateTime<Utc>,
    ) -> Result<Result<SkillWrite, SkillError>> {
        let akey = agent.to_string();
        let mut tx = crate::begin_write(&self.pool).await?;
        let Some(target) =
            revision_by_id(&mut tx, &self.tid, self.tenant_id(), &akey, revision).await?
        else {
            return Ok(Err(SkillError::RevisionNotFound));
        };
        let Some(after) = &target.after else {
            return Ok(Err(SkillError::RestoreOfDelete));
        };
        let draft = match validate_skill_draft(after) {
            Ok(d) => d,
            Err(e) => return Ok(Err(e)),
        };
        let id = target.skill_id;
        let current = skill_by_id(&mut tx, &self.tid, self.tenant_id(), &akey, id).await?;
        let skill = match &current {
            Some(_) => {
                if name_taken(&mut tx, &self.tid, &akey, &draft.name_key(), Some(id)).await? {
                    return Ok(Err(SkillError::DuplicateName));
                }
                match update_skill_row(&mut tx, &self.tid, &akey, id, &draft, &actor.id, now)
                    .await?
                {
                    Ok(true) => {}
                    Ok(false) => return Ok(Err(SkillError::NotFound)),
                    Err(e) => return Ok(Err(e)),
                }
                skill_by_id(&mut tx, &self.tid, self.tenant_id(), &akey, id)
                    .await?
                    .ok_or_else(|| StoreError::Corrupt("restored skill vanished".into()))?
            }
            None => {
                if name_taken(&mut tx, &self.tid, &akey, &draft.name_key(), None).await? {
                    return Ok(Err(SkillError::DuplicateName));
                }
                if count_skills(&mut tx, &self.tid, &akey).await? >= MAX_SKILLS_PER_AGENT {
                    return Ok(Err(SkillError::TooManySkills));
                }
                match insert_skill(
                    &mut tx,
                    &self.tid,
                    self.tenant_id(),
                    agent,
                    id,
                    &draft,
                    &actor.id,
                    now,
                )
                .await?
                {
                    Ok(s) => s,
                    Err(e) => return Ok(Err(e)),
                }
            }
        };
        let revision = record(
            &mut tx,
            self,
            agent,
            id,
            SkillRevisionAction::Restore,
            current.map(|c| c.draft()),
            Some(draft),
            Some(target.id),
            actor,
            now,
        )
        .await?;
        tx.commit().await?;
        Ok(Ok(SkillWrite { skill, revision }))
    }
}

#[cfg(test)]
mod tests;
