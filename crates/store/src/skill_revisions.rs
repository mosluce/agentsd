//! Skill revisions (skill-direct-apply D1, D2): the history of every change
//! to an agent's skills.
//!
//! Each create, update, delete and restore writes one [`SkillRevision`] in
//! the same transaction as the change (see [`crate::skills`]); migration
//! 0019 added `baseline` revisions for the skills that existed at upgrade
//! time and backfilled approved skill proposals. A revision keeps full
//! before/after snapshots, so restoring and comparing never replay diffs
//! and trimming the oldest revisions (at most
//! [`MAX_SKILL_REVISIONS_PER_SKILL`] per skill) never breaks later ones.
//!
//! Revisions outlive their skill (no foreign key on `skill_id`) and are
//! deleted with their agent. Every query is scoped to the tenant and agent:
//! an id of another tenant or agent is reported as missing.
//!
//! Revision ids are increasing integers; the newest revision has the
//! largest id, and that is the order of the history.

use std::fmt;
use std::str::FromStr;

use agents_core::{AgentKey, TenantId, TenantRole};
use chrono::{DateTime, Utc};
use sqlx::SqliteConnection;

use crate::skills::{
    MAX_SKILL_REVISIONS_PER_SKILL, MAX_SKILL_SOURCE_EXCERPT_CHARS, SkillDraft, SkillId,
    skill_name_key,
};
use crate::tenant::TenantStore;
use crate::{Result, StoreError, parse_agent_key};

/// Revisions per page of the agent-wide change list (web-console D7).
pub const SKILL_REVISIONS_PAGE_SIZE: u32 = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, sqlx::Type)]
#[sqlx(transparent)]
pub struct SkillRevisionId(pub i64);

impl fmt::Display for SkillRevisionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for SkillRevisionId {
    type Err = std::num::ParseIntError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.trim().parse().map(Self)
    }
}

/// What a revision records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SkillRevisionAction {
    Create,
    Update,
    Delete,
    /// Content copied from an earlier revision (see
    /// [`SkillRevision::restored_from`]); may re-create a deleted skill.
    Restore,
    /// The skill's content when the revision history started (migration
    /// 0019).
    Baseline,
}

impl SkillRevisionAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Update => "update",
            Self::Delete => "delete",
            Self::Restore => "restore",
            Self::Baseline => "baseline",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "create" => Self::Create,
            "update" => Self::Update,
            "delete" => Self::Delete,
            "restore" => Self::Restore,
            "baseline" => Self::Baseline,
            _ => return None,
        })
    }
}

/// Where a skill change was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SkillChangeVia {
    /// By the agent in a chat run, for the member who triggered it.
    Chat,
    /// By a member in the web console.
    Console,
    /// Written by migration 0019 (baselines).
    Migration,
}

impl SkillChangeVia {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Console => "console",
            Self::Migration => "migration",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "chat" => Self::Chat,
            "console" => Self::Console,
            "migration" => Self::Migration,
            _ => return None,
        })
    }
}

/// Where in a chat a change was requested, filled in by the platform from
/// the triggering message (never by the model). Tenant data: shown in the
/// console only, never in chat history (skill-direct-apply D5) or the
/// security log.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillChatSource {
    /// `discord` or `line`.
    pub channel_kind: String,
    pub guild_id: Option<String>,
    pub channel_id: Option<String>,
    pub thread_id: Option<String>,
    /// Id of the agent run that made the change.
    pub run_id: String,
    /// Start of the triggering message (cut to
    /// [`MAX_SKILL_SOURCE_EXCERPT_CHARS`] when stored).
    pub source_excerpt: Option<String>,
}

/// Who makes a skill change and from where (skill-direct-apply D2). The
/// caller has checked that `id` is a tenant member with `role`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillChangeActor {
    /// Discord user id of the member (for a LINE author: the linked
    /// Discord id).
    pub id: String,
    /// Display name, when known (shown in the history).
    pub name: Option<String>,
    /// `None` for a non-member acting in an `auto` LINE group
    /// (line-group-skill-edit-mode D3).
    pub role: Option<TenantRole>,
    /// The chat the change came from; `None` for the console.
    pub chat: Option<SkillChatSource>,
}

impl SkillChangeActor {
    /// A member acting in the console.
    pub fn console(id: impl Into<String>, name: Option<String>, role: TenantRole) -> Self {
        Self {
            id: id.into(),
            name,
            role: Some(role),
            chat: None,
        }
    }

    /// A member acting through the agent in a chat.
    pub fn chat(
        id: impl Into<String>,
        name: Option<String>,
        role: TenantRole,
        source: SkillChatSource,
    ) -> Self {
        Self {
            id: id.into(),
            name,
            role: Some(role),
            chat: Some(source),
        }
    }

    /// A non-member acting through the agent in an `auto` LINE group
    /// (line-group-skill-edit-mode D3): `id` is the `line:<user id>`
    /// requester and there is no role.
    pub fn chat_guest(
        id: impl Into<String>,
        name: Option<String>,
        source: SkillChatSource,
    ) -> Self {
        Self {
            id: id.into(),
            name,
            role: None,
            chat: Some(source),
        }
    }

    /// [`SkillChangeVia::Chat`] with a chat source, else
    /// [`SkillChangeVia::Console`].
    pub fn via(&self) -> SkillChangeVia {
        if self.chat.is_some() {
            SkillChangeVia::Chat
        } else {
            SkillChangeVia::Console
        }
    }
}

/// One recorded change of a skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillRevision {
    pub id: SkillRevisionId,
    pub tenant_id: TenantId,
    pub agent_key: AgentKey,
    /// The skill (which may since have been deleted).
    pub skill_id: SkillId,
    pub action: SkillRevisionAction,
    /// The content before the change; `None` for create, baseline, and a
    /// restore that re-created a deleted skill.
    pub before: Option<SkillDraft>,
    /// The content after the change; `None` for delete.
    pub after: Option<SkillDraft>,
    /// For a restore: the revision whose content was restored.
    pub restored_from: Option<SkillRevisionId>,
    pub actor_id: String,
    pub actor_name: Option<String>,
    /// The actor's role at the time; `None` when unknown (backfilled rows
    /// of non-members).
    pub actor_role: Option<TenantRole>,
    pub via: SkillChangeVia,
    /// Set when `via` is [`SkillChangeVia::Chat`].
    pub chat: Option<SkillChatSource>,
    pub created_at: DateTime<Utc>,
}

impl SkillRevision {
    /// The skill's name in this revision (after the change, or before it
    /// for a delete).
    pub fn skill_name(&self) -> &str {
        self.after
            .as_ref()
            .or(self.before.as_ref())
            .map(|d| d.name.as_str())
            .unwrap_or_default()
    }
}

/// Filter of [`TenantStore::agent_skill_revisions`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillRevisionFilter {
    /// Only revisions by this actor id.
    pub actor: Option<String>,
    /// Only revisions made this way.
    pub via: Option<SkillChangeVia>,
    /// At most this many revisions (default [`SKILL_REVISIONS_PAGE_SIZE`]).
    pub limit: u32,
    /// Skip this many (newest first).
    pub offset: u32,
}

impl Default for SkillRevisionFilter {
    fn default() -> Self {
        Self {
            actor: None,
            via: None,
            limit: SKILL_REVISIONS_PAGE_SIZE,
            offset: 0,
        }
    }
}

/// One page of [`TenantStore::agent_skill_revisions`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillRevisionPage {
    /// Newest first.
    pub revisions: Vec<SkillRevision>,
    /// More revisions match after this page.
    pub has_more: bool,
}

/// Someone who changed a skill of the agent (for the console's filter).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillRevisionActor {
    pub id: String,
    /// Their most recent display name, when known.
    pub name: Option<String>,
}

#[derive(sqlx::FromRow)]
struct RevisionRow {
    id: SkillRevisionId,
    agent_key: String,
    skill_id: SkillId,
    action: String,
    before_name: Option<String>,
    before_description: Option<String>,
    before_body: Option<String>,
    after_name: Option<String>,
    after_description: Option<String>,
    after_body: Option<String>,
    restored_from: Option<SkillRevisionId>,
    actor_id: String,
    actor_name: Option<String>,
    actor_role: Option<String>,
    via: String,
    channel_kind: Option<String>,
    guild_id: Option<String>,
    channel_id: Option<String>,
    thread_id: Option<String>,
    run_id: Option<String>,
    source_excerpt: Option<String>,
    created_at: DateTime<Utc>,
}

const REVISION_COLUMNS: &str = "id, agent_key, skill_id, action, before_name, \
     before_description, before_body, after_name, after_description, after_body, restored_from, \
     actor_id, actor_name, actor_role, via, channel_kind, guild_id, channel_id, thread_id, \
     run_id, source_excerpt, created_at";

fn snapshot(
    name: Option<String>,
    description: Option<String>,
    body: Option<String>,
) -> Option<SkillDraft> {
    name.map(|name| SkillDraft {
        name,
        description: description.unwrap_or_default(),
        body: body.unwrap_or_default(),
    })
}

impl RevisionRow {
    fn into_revision(self, tenant_id: TenantId) -> Result<SkillRevision> {
        let action = SkillRevisionAction::parse(&self.action).ok_or_else(|| {
            StoreError::Corrupt(format!("unknown skill revision action {:?}", self.action))
        })?;
        let via = SkillChangeVia::parse(&self.via).ok_or_else(|| {
            StoreError::Corrupt(format!("unknown skill change via {:?}", self.via))
        })?;
        let actor_role = self
            .actor_role
            .as_deref()
            .map(TenantRole::from_str)
            .transpose()
            .map_err(|e| StoreError::Corrupt(e.to_string()))?;
        let chat = self.channel_kind.map(|channel_kind| SkillChatSource {
            channel_kind,
            guild_id: self.guild_id,
            channel_id: self.channel_id,
            thread_id: self.thread_id,
            run_id: self.run_id.unwrap_or_default(),
            source_excerpt: self.source_excerpt,
        });
        Ok(SkillRevision {
            id: self.id,
            tenant_id,
            agent_key: parse_agent_key(&self.agent_key)?,
            skill_id: self.skill_id,
            action,
            before: snapshot(self.before_name, self.before_description, self.before_body),
            after: snapshot(self.after_name, self.after_description, self.after_body),
            restored_from: self.restored_from,
            actor_id: self.actor_id,
            actor_name: self.actor_name,
            actor_role,
            via,
            chat,
            created_at: self.created_at,
        })
    }
}

/// Revision `id` of the agent, `None` if it belongs to another agent or
/// tenant.
pub(crate) async fn revision_by_id(
    conn: &mut SqliteConnection,
    tid: &str,
    tenant_id: TenantId,
    akey: &str,
    id: SkillRevisionId,
) -> Result<Option<SkillRevision>> {
    let sql = format!(
        "SELECT {REVISION_COLUMNS} FROM skill_revisions
         WHERE tenant_id = ? AND agent_key = ? AND id = ?"
    );
    sqlx::query_as::<_, RevisionRow>(sqlx::AssertSqlSafe(sql))
        .bind(tid)
        .bind(akey)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
        .map(|r| r.into_revision(tenant_id))
        .transpose()
}

/// A revision to record (see [`insert_revision`]).
pub(crate) struct NewRevision<'a> {
    pub tid: &'a str,
    pub tenant_id: TenantId,
    pub agent: AgentKey,
    pub skill_id: SkillId,
    pub action: SkillRevisionAction,
    pub before: Option<SkillDraft>,
    pub after: Option<SkillDraft>,
    pub restored_from: Option<SkillRevisionId>,
    pub actor: &'a SkillChangeActor,
    pub at: DateTime<Utc>,
}

/// Writes `new` and deletes the skill's oldest revisions beyond
/// [`MAX_SKILL_REVISIONS_PER_SKILL`]. Call inside the transaction of the
/// change it records: if this fails, the change is rolled back with it.
pub(crate) async fn insert_revision(
    conn: &mut SqliteConnection,
    new: NewRevision<'_>,
) -> Result<SkillRevision> {
    let akey = new.agent.to_string();
    let actor = new.actor;
    let chat = actor.chat.as_ref();
    let (before, after) = (new.before.as_ref(), new.after.as_ref());
    let id: SkillRevisionId = sqlx::query_scalar(
        "INSERT INTO skill_revisions (tenant_id, agent_key, skill_id, action,
            before_name, before_description, before_body,
            after_name, after_description, after_body, restored_from,
            actor_id, actor_name, actor_role, via,
            channel_kind, guild_id, channel_id, thread_id, run_id, source_excerpt, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         RETURNING id",
    )
    .bind(new.tid)
    .bind(&akey)
    .bind(new.skill_id)
    .bind(new.action.as_str())
    .bind(before.map(|d| &d.name))
    .bind(before.map(|d| &d.description))
    .bind(before.map(|d| &d.body))
    .bind(after.map(|d| &d.name))
    .bind(after.map(|d| &d.description))
    .bind(after.map(|d| &d.body))
    .bind(new.restored_from)
    .bind(&actor.id)
    .bind(&actor.name)
    .bind(actor.role.map(TenantRole::as_str))
    .bind(actor.via().as_str())
    .bind(chat.map(|c| &c.channel_kind))
    .bind(chat.and_then(|c| c.guild_id.as_ref()))
    .bind(chat.and_then(|c| c.channel_id.as_ref()))
    .bind(chat.and_then(|c| c.thread_id.as_ref()))
    .bind(chat.map(|c| &c.run_id))
    .bind(chat.and_then(|c| c.source_excerpt.as_deref()).map(excerpt))
    .bind(new.at)
    .fetch_one(&mut *conn)
    .await?;
    sqlx::query(
        "DELETE FROM skill_revisions
         WHERE tenant_id = ?1 AND agent_key = ?2 AND skill_id = ?3 AND id <= (
            SELECT id FROM skill_revisions
            WHERE tenant_id = ?1 AND agent_key = ?2 AND skill_id = ?3
            ORDER BY id DESC LIMIT 1 OFFSET ?4)",
    )
    .bind(new.tid)
    .bind(&akey)
    .bind(new.skill_id)
    .bind(MAX_SKILL_REVISIONS_PER_SKILL)
    .execute(&mut *conn)
    .await?;
    revision_by_id(conn, new.tid, new.tenant_id, &akey, id)
        .await?
        .ok_or_else(|| StoreError::Corrupt("inserted skill revision vanished".into()))
}

fn excerpt(s: &str) -> String {
    s.chars().take(MAX_SKILL_SOURCE_EXCERPT_CHARS).collect()
}

impl TenantStore {
    /// Revision `id` of `agent`. `None` if it belongs to another agent or
    /// tenant.
    pub async fn skill_revision(
        &self,
        agent: AgentKey,
        id: SkillRevisionId,
    ) -> Result<Option<SkillRevision>> {
        let mut conn = self.pool.acquire().await?;
        revision_by_id(
            &mut conn,
            &self.tid,
            self.tenant_id(),
            &agent.to_string(),
            id,
        )
        .await
    }

    /// The history of skill `skill` of `agent`, newest first, also after
    /// the skill was deleted. Empty for a skill of another agent or tenant.
    pub async fn skill_revisions(
        &self,
        agent: AgentKey,
        skill: SkillId,
    ) -> Result<Vec<SkillRevision>> {
        let sql = format!(
            "SELECT {REVISION_COLUMNS} FROM skill_revisions
             WHERE tenant_id = ? AND agent_key = ? AND skill_id = ?
             ORDER BY id DESC"
        );
        sqlx::query_as::<_, RevisionRow>(sqlx::AssertSqlSafe(sql))
            .bind(&self.tid)
            .bind(agent.to_string())
            .bind(skill)
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(|r| r.into_revision(self.tenant_id()))
            .collect()
    }

    /// The skill of `agent` that `name` refers to (ignoring case and
    /// surrounding whitespace), for history lookups: the current skill with
    /// that name, else the skill that most recently had that name in its
    /// history (e.g. a deleted skill). `None` if no skill ever had it.
    pub async fn skill_id_in_history(
        &self,
        agent: AgentKey,
        name: &str,
    ) -> Result<Option<SkillId>> {
        if let Some(s) = self.skill_by_name(agent, name).await? {
            return Ok(Some(s.id));
        }
        let key = skill_name_key(name);
        let rows: Vec<(SkillId, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT skill_id, after_name, before_name FROM skill_revisions
             WHERE tenant_id = ? AND agent_key = ? ORDER BY id DESC",
        )
        .bind(&self.tid)
        .bind(agent.to_string())
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().find_map(|(id, after, before)| {
            [after, before]
                .into_iter()
                .flatten()
                .any(|n| skill_name_key(&n) == key)
                .then_some(id)
        }))
    }

    /// Revisions of every skill of `agent` (including deleted ones), newest
    /// first, narrowed by `filter` (skill-direct-apply D7).
    pub async fn agent_skill_revisions(
        &self,
        agent: AgentKey,
        filter: &SkillRevisionFilter,
    ) -> Result<SkillRevisionPage> {
        let mut q = sqlx::QueryBuilder::<sqlx::Sqlite>::new(format!(
            "SELECT {REVISION_COLUMNS} FROM skill_revisions WHERE tenant_id = "
        ));
        q.push_bind(&self.tid)
            .push(" AND agent_key = ")
            .push_bind(agent.to_string());
        if let Some(actor) = &filter.actor {
            q.push(" AND actor_id = ").push_bind(actor.clone());
        }
        if let Some(via) = filter.via {
            q.push(" AND via = ").push_bind(via.as_str());
        }
        q.push(" ORDER BY id DESC LIMIT ")
            .push_bind(i64::from(filter.limit) + 1)
            .push(" OFFSET ")
            .push_bind(i64::from(filter.offset));
        let rows: Vec<RevisionRow> = q.build_query_as().fetch_all(&self.pool).await?;
        let has_more = rows.len() > filter.limit as usize;
        let revisions = rows
            .into_iter()
            .take(filter.limit as usize)
            .map(|r| r.into_revision(self.tenant_id()))
            .collect::<Result<_>>()?;
        Ok(SkillRevisionPage {
            revisions,
            has_more,
        })
    }

    /// Everyone who changed a skill of `agent`, with their latest display
    /// name, most recent first (choices for the console's actor filter).
    pub async fn skill_revision_actors(&self, agent: AgentKey) -> Result<Vec<SkillRevisionActor>> {
        let rows: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT actor_id,
                (SELECT r2.actor_name FROM skill_revisions r2
                 WHERE r2.tenant_id = r.tenant_id AND r2.agent_key = r.agent_key
                   AND r2.actor_id = r.actor_id AND r2.actor_name IS NOT NULL
                 ORDER BY r2.id DESC LIMIT 1)
             FROM skill_revisions r
             WHERE tenant_id = ? AND agent_key = ?
             GROUP BY actor_id
             ORDER BY MAX(id) DESC",
        )
        .bind(&self.tid)
        .bind(agent.to_string())
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(id, name)| SkillRevisionActor { id, name })
            .collect())
    }
}

#[cfg(test)]
mod tests;
