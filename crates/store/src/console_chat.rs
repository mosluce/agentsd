//! The console chat (console-webchat D3): member DMs and shared sessions
//! (`console_threads`) and what the members see in them (`console_entries`).
//!
//! A thread's id is also the conversation key of the agent's model history
//! (channel kind [`CONSOLE_CHANNEL_KIND`]). A session also has a
//! `channel_bindings` row keyed by its id, so schedules can deliver to it.

use agents_core::{AgentId, AgentKey};
use chrono::{DateTime, Utc};

use crate::operator::OperatorStore;
use crate::tenant::TenantStore;
use crate::{Result, StoreError, now, parse_agent_id, parse_agent_key};

/// Channel kind of console conversations.
pub const CONSOLE_CHANNEL_KIND: &str = "console";
/// Longest session name, in characters.
pub const MAX_CONSOLE_SESSION_NAME_CHARS: usize = 80;
/// Id prefix of session threads.
pub const CONSOLE_SESSION_PREFIX: &str = "s_";
/// Id prefix of DM threads.
pub const CONSOLE_DM_PREFIX: &str = "d_";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConsoleThreadKind {
    Dm,
    Session,
}

impl ConsoleThreadKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dm => "dm",
            Self::Session => "session",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        match s {
            "dm" => Ok(Self::Dm),
            "session" => Ok(Self::Session),
            other => Err(StoreError::Corrupt(format!(
                "unknown console thread kind {other:?}"
            ))),
        }
    }

    /// The kind a thread id names, from its prefix.
    pub fn of_id(id: &str) -> Option<Self> {
        if id.starts_with(CONSOLE_SESSION_PREFIX) {
            Some(Self::Session)
        } else if id.starts_with(CONSOLE_DM_PREFIX) {
            Some(Self::Dm)
        } else {
            None
        }
    }
}

/// A member's DM with an agent, or a shared session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleThread {
    pub id: String,
    pub kind: ConsoleThreadKind,
    pub agent_key: AgentKey,
    /// The agent's current slug.
    pub agent_slug: AgentId,
    /// The agent's current display name.
    pub agent_name: String,
    /// Whether the agent is disabled.
    pub agent_disabled: bool,
    /// The DM's member; `None` for sessions.
    pub person_id: Option<String>,
    /// The session's name; `None` for DMs.
    pub name: Option<String>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct ThreadRow {
    id: String,
    kind: String,
    agent_key: String,
    slug: String,
    agent_name: String,
    disabled: bool,
    person_id: Option<String>,
    name: Option<String>,
    created_by: String,
    created_at: DateTime<Utc>,
}

impl TryFrom<ThreadRow> for ConsoleThread {
    type Error = StoreError;
    fn try_from(r: ThreadRow) -> Result<Self> {
        Ok(Self {
            id: r.id,
            kind: ConsoleThreadKind::parse(&r.kind)?,
            agent_key: parse_agent_key(&r.agent_key)?,
            agent_slug: parse_agent_id(r.slug)?,
            agent_name: r.agent_name,
            agent_disabled: r.disabled,
            person_id: r.person_id,
            name: r.name,
            created_by: r.created_by,
            created_at: r.created_at,
        })
    }
}

const SELECT_THREAD: &str = "SELECT t.id, t.kind, t.agent_key, a.slug, a.name AS agent_name, \
     a.disabled, t.person_id, t.name, t.created_by, t.created_at \
     FROM console_threads t \
     JOIN agents a ON a.tenant_id = t.tenant_id AND a.agent_key = t.agent_key";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConsoleEntryKind {
    /// A member's message.
    Human,
    /// The agent's reply to a run.
    Reply,
    /// A platform notice (refusals, errors, proposal decisions).
    Notice,
    /// A scheduled run's result.
    Schedule,
    /// A schedule proposal notice.
    Proposal,
    /// Marks where a new DM conversation starts.
    Divider,
}

impl ConsoleEntryKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Human => "human",
            Self::Reply => "reply",
            Self::Notice => "notice",
            Self::Schedule => "schedule",
            Self::Proposal => "proposal",
            Self::Divider => "divider",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "human" => Self::Human,
            "reply" => Self::Reply,
            "notice" => Self::Notice,
            "schedule" => Self::Schedule,
            "proposal" => Self::Proposal,
            "divider" => Self::Divider,
            other => {
                return Err(StoreError::Corrupt(format!(
                    "unknown console entry kind {other:?}"
                )));
            }
        })
    }
}

/// Processing state of a member's message that triggered a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConsoleEntryStatus {
    Working,
    Done,
    Failed,
}

impl ConsoleEntryStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "working" => Self::Working,
            "done" => Self::Done,
            "failed" => Self::Failed,
            other => {
                return Err(StoreError::Corrupt(format!(
                    "unknown console entry status {other:?}"
                )));
            }
        })
    }
}

/// One line of a thread's transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsoleEntry {
    pub thread_id: String,
    pub seq: i64,
    pub kind: ConsoleEntryKind,
    pub author_person: Option<String>,
    pub author_name: Option<String>,
    pub text: String,
    pub triggered: bool,
    pub status: Option<ConsoleEntryStatus>,
    pub created_at: DateTime<Utc>,
}

/// Input for [`TenantStore::append_console_entry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewConsoleEntry {
    pub kind: ConsoleEntryKind,
    pub author_person: Option<String>,
    pub author_name: Option<String>,
    pub text: String,
    pub triggered: bool,
    pub status: Option<ConsoleEntryStatus>,
}

impl NewConsoleEntry {
    /// An entry of `kind` without an author (replies, notices, …).
    pub fn system(kind: ConsoleEntryKind, text: impl Into<String>) -> Self {
        Self {
            kind,
            author_person: None,
            author_name: None,
            text: text.into(),
            triggered: false,
            status: None,
        }
    }
}

#[derive(sqlx::FromRow)]
struct EntryRow {
    thread_id: String,
    seq: i64,
    kind: String,
    author_person: Option<String>,
    author_name: Option<String>,
    text: String,
    triggered: bool,
    status: Option<String>,
    created_at: DateTime<Utc>,
}

impl TryFrom<EntryRow> for ConsoleEntry {
    type Error = StoreError;
    fn try_from(r: EntryRow) -> Result<Self> {
        Ok(Self {
            thread_id: r.thread_id,
            seq: r.seq,
            kind: ConsoleEntryKind::parse(&r.kind)?,
            author_person: r.author_person,
            author_name: r.author_name,
            text: r.text,
            triggered: r.triggered,
            status: r
                .status
                .as_deref()
                .map(ConsoleEntryStatus::parse)
                .transpose()?,
            created_at: r.created_at,
        })
    }
}

const ENTRY_COLUMNS: &str =
    "thread_id, seq, kind, author_person, author_name, text, triggered, status, created_at";

fn new_thread_id(kind: ConsoleThreadKind) -> String {
    let prefix = match kind {
        ConsoleThreadKind::Dm => CONSOLE_DM_PREFIX,
        ConsoleThreadKind::Session => CONSOLE_SESSION_PREFIX,
    };
    format!("{prefix}{}", uuid::Uuid::new_v4().simple())
}

/// Deletes the agent's model conversations (with messages and compactions,
/// by cascade) of console thread `id`, superseded ones included.
async fn delete_model_conversations(
    conn: &mut sqlx::SqliteConnection,
    tid: &str,
    id: &str,
) -> Result<()> {
    sqlx::query(
        "DELETE FROM conversations
         WHERE tenant_id = ? AND channel_kind = ? AND conversation_key = ?",
    )
    .bind(tid)
    .bind(CONSOLE_CHANNEL_KIND)
    .bind(id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

impl TenantStore {
    /// Creates a shared session bound to `agent`, with its
    /// `channel_bindings` row, in one transaction. [`StoreError::NotFound`]
    /// if the tenant has no such agent.
    pub async fn create_console_session(
        &self,
        agent: AgentKey,
        name: &str,
        created_by: &str,
    ) -> Result<ConsoleThread> {
        let id = new_thread_id(ConsoleThreadKind::Session);
        let at = now();
        let mut tx = crate::begin_write(&self.pool).await?;
        let res = sqlx::query(
            "INSERT INTO console_threads (id, tenant_id, agent_key, kind, name, created_by, created_at)
             VALUES (?, ?, ?, 'session', ?, ?, ?)",
        )
        .bind(&id)
        .bind(&self.tid)
        .bind(agent.to_string())
        .bind(name)
        .bind(created_by)
        .bind(at)
        .execute(&mut *tx)
        .await;
        match res {
            Ok(_) => {}
            Err(e) if crate::is_foreign_key_violation(&e) => {
                return Err(StoreError::NotFound(format!("agent {agent}")));
            }
            Err(e) => return Err(e.into()),
        }
        sqlx::query(
            "INSERT INTO channel_bindings (tenant_id, channel_kind, channel_key, agent_key, bound_by, bound_at)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(&self.tid)
        .bind(CONSOLE_CHANNEL_KIND)
        .bind(&id)
        .bind(agent.to_string())
        .bind(created_by)
        .bind(at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.console_thread(&id)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("console thread {id}")))
    }

    /// The DM of member `person` with `agent`, created on first use.
    /// [`StoreError::NotFound`] if the tenant has no such agent.
    pub async fn console_dm(&self, person: &str, agent: AgentKey) -> Result<ConsoleThread> {
        if let Some(t) = self.find_console_dm(person, agent).await? {
            return Ok(t);
        }
        let id = new_thread_id(ConsoleThreadKind::Dm);
        let mut tx = crate::begin_write(&self.pool).await?;
        let res = sqlx::query(
            "INSERT INTO console_threads (id, tenant_id, agent_key, kind, person_id, created_by, created_at)
             VALUES (?, ?, ?, 'dm', ?, ?, ?)
             ON CONFLICT DO NOTHING",
        )
        .bind(&id)
        .bind(&self.tid)
        .bind(agent.to_string())
        .bind(person)
        .bind(person)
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
        self.find_console_dm(person, agent)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("agent {agent}")))
    }

    async fn find_console_dm(
        &self,
        person: &str,
        agent: AgentKey,
    ) -> Result<Option<ConsoleThread>> {
        let sql = format!(
            "{SELECT_THREAD} WHERE t.tenant_id = ? AND t.kind = 'dm' AND t.person_id = ? AND t.agent_key = ?"
        );
        sqlx::query_as::<_, ThreadRow>(sqlx::AssertSqlSafe(sql))
            .bind(&self.tid)
            .bind(person)
            .bind(agent.to_string())
            .fetch_optional(&self.pool)
            .await?
            .map(ConsoleThread::try_from)
            .transpose()
    }

    /// One of this tenant's console threads.
    pub async fn console_thread(&self, id: &str) -> Result<Option<ConsoleThread>> {
        let sql = format!("{SELECT_THREAD} WHERE t.tenant_id = ? AND t.id = ?");
        sqlx::query_as::<_, ThreadRow>(sqlx::AssertSqlSafe(sql))
            .bind(&self.tid)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
            .map(ConsoleThread::try_from)
            .transpose()
    }

    /// All shared sessions, by name.
    pub async fn console_sessions(&self) -> Result<Vec<ConsoleThread>> {
        let sql = format!(
            "{SELECT_THREAD} WHERE t.tenant_id = ? AND t.kind = 'session'
             ORDER BY t.name COLLATE NOCASE, t.created_at"
        );
        sqlx::query_as::<_, ThreadRow>(sqlx::AssertSqlSafe(sql))
            .bind(&self.tid)
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(ConsoleThread::try_from)
            .collect()
    }

    /// Renames a shared session. Returns false if there is no such session.
    pub async fn rename_console_session(&self, id: &str, name: &str) -> Result<bool> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let done = sqlx::query(
            "UPDATE console_threads SET name = ? WHERE tenant_id = ? AND id = ? AND kind = 'session'",
        )
        .bind(name)
        .bind(&self.tid)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(done.rows_affected() > 0)
    }

    /// Deletes a shared session: its transcript, its binding and the agent's
    /// model conversations of it. Returns false if there is no such session.
    pub async fn delete_console_session(&self, id: &str) -> Result<bool> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let done = sqlx::query(
            "DELETE FROM console_threads WHERE tenant_id = ? AND id = ? AND kind = 'session'",
        )
        .bind(&self.tid)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        if done.rows_affected() == 0 {
            return Ok(false);
        }
        sqlx::query(
            "DELETE FROM channel_bindings WHERE tenant_id = ? AND channel_kind = ? AND channel_key = ?",
        )
        .bind(&self.tid)
        .bind(CONSOLE_CHANNEL_KIND)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        delete_model_conversations(&mut tx, &self.tid, id).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Deletes every DM of member `person` (transcripts and model
    /// conversations), on an existing transaction. Used when the member
    /// leaves the tenant.
    pub(crate) async fn delete_console_dms_in(
        &self,
        conn: &mut sqlx::SqliteConnection,
        person: &str,
    ) -> Result<()> {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM console_threads WHERE tenant_id = ? AND kind = 'dm' AND person_id = ?",
        )
        .bind(&self.tid)
        .bind(person)
        .fetch_all(&mut *conn)
        .await?;
        for id in &ids {
            delete_model_conversations(conn, &self.tid, id).await?;
        }
        sqlx::query(
            "DELETE FROM console_threads WHERE tenant_id = ? AND kind = 'dm' AND person_id = ?",
        )
        .bind(&self.tid)
        .bind(person)
        .execute(&mut *conn)
        .await?;
        Ok(())
    }

    /// Appends an entry to a thread's transcript and returns it with its
    /// seq. [`StoreError::NotFound`] if the thread does not exist.
    pub async fn append_console_entry(
        &self,
        thread_id: &str,
        entry: &NewConsoleEntry,
    ) -> Result<ConsoleEntry> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let seq: Option<i64> = sqlx::query_scalar(
            "UPDATE console_threads SET next_seq = next_seq + 1
             WHERE tenant_id = ? AND id = ? RETURNING next_seq - 1",
        )
        .bind(&self.tid)
        .bind(thread_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(seq) = seq else {
            return Err(StoreError::NotFound(format!("console thread {thread_id}")));
        };
        let at = now();
        sqlx::query(
            "INSERT INTO console_entries
                (thread_id, tenant_id, seq, kind, author_person, author_name, text, triggered, status, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(thread_id)
        .bind(&self.tid)
        .bind(seq)
        .bind(entry.kind.as_str())
        .bind(entry.author_person.as_deref())
        .bind(entry.author_name.as_deref())
        .bind(&entry.text)
        .bind(entry.triggered)
        .bind(entry.status.map(ConsoleEntryStatus::as_str))
        .bind(at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(ConsoleEntry {
            thread_id: thread_id.to_owned(),
            seq,
            kind: entry.kind,
            author_person: entry.author_person.clone(),
            author_name: entry.author_name.clone(),
            text: entry.text.clone(),
            triggered: entry.triggered,
            status: entry.status,
            created_at: at,
        })
    }

    /// Entries of a thread with `seq > after`, oldest first, at most
    /// `limit`.
    pub async fn console_entries_after(
        &self,
        thread_id: &str,
        after: i64,
        limit: u32,
    ) -> Result<Vec<ConsoleEntry>> {
        let sql = format!(
            "SELECT {ENTRY_COLUMNS} FROM console_entries
             WHERE tenant_id = ? AND thread_id = ? AND seq > ? ORDER BY seq LIMIT ?"
        );
        sqlx::query_as::<_, EntryRow>(sqlx::AssertSqlSafe(sql))
            .bind(&self.tid)
            .bind(thread_id)
            .bind(after)
            .bind(i64::from(limit))
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(ConsoleEntry::try_from)
            .collect()
    }

    /// The last `limit` entries of a thread, oldest first.
    pub async fn console_entries_tail(
        &self,
        thread_id: &str,
        limit: u32,
    ) -> Result<Vec<ConsoleEntry>> {
        let sql = format!(
            "SELECT * FROM (SELECT {ENTRY_COLUMNS} FROM console_entries
                WHERE tenant_id = ? AND thread_id = ? ORDER BY seq DESC LIMIT ?)
             ORDER BY seq"
        );
        sqlx::query_as::<_, EntryRow>(sqlx::AssertSqlSafe(sql))
            .bind(&self.tid)
            .bind(thread_id)
            .bind(i64::from(limit))
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(ConsoleEntry::try_from)
            .collect()
    }

    /// One entry of a thread.
    pub async fn console_entry(&self, thread_id: &str, seq: i64) -> Result<Option<ConsoleEntry>> {
        let sql = format!(
            "SELECT {ENTRY_COLUMNS} FROM console_entries WHERE tenant_id = ? AND thread_id = ? AND seq = ?"
        );
        sqlx::query_as::<_, EntryRow>(sqlx::AssertSqlSafe(sql))
            .bind(&self.tid)
            .bind(thread_id)
            .bind(seq)
            .fetch_optional(&self.pool)
            .await?
            .map(ConsoleEntry::try_from)
            .transpose()
    }

    /// Sets the processing state of an entry. Returns false if there is no
    /// such entry.
    pub async fn set_console_entry_status(
        &self,
        thread_id: &str,
        seq: i64,
        status: ConsoleEntryStatus,
    ) -> Result<bool> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let done = sqlx::query(
            "UPDATE console_entries SET status = ? WHERE tenant_id = ? AND thread_id = ? AND seq = ?",
        )
        .bind(status.as_str())
        .bind(&self.tid)
        .bind(thread_id)
        .bind(seq)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(done.rows_affected() > 0)
    }
}

impl OperatorStore {
    /// Marks entries still `working` that were written before `before` as
    /// `failed` (console-webchat D4: runs lost to a restart). Returns how
    /// many were changed.
    pub async fn fail_stale_console_entries(&self, before: DateTime<Utc>) -> Result<u64> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let done = sqlx::query(
            "UPDATE console_entries SET status = 'failed' WHERE status = 'working' AND created_at < ?",
        )
        .bind(before)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(done.rows_affected())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;
    use crate::test_util::definition;

    async fn setup() -> (Store, TenantStore, AgentKey) {
        let store = Store::open_in_memory().await.unwrap();
        let tenant = store.operator().create_tenant("t", "owner").await.unwrap();
        let ts = store.tenant(tenant.id);
        let agent = ts.create_agent(definition("helper")).await.unwrap().key;
        (store, ts, agent)
    }

    fn human(text: &str) -> NewConsoleEntry {
        NewConsoleEntry {
            kind: ConsoleEntryKind::Human,
            author_person: Some("owner".into()),
            author_name: Some("Mei".into()),
            text: text.into(),
            triggered: true,
            status: Some(ConsoleEntryStatus::Working),
        }
    }

    #[tokio::test]
    async fn session_has_a_binding_and_lists() {
        let (_s, ts, agent) = setup().await;
        let s = ts
            .create_console_session(agent, "Marketing", "owner")
            .await
            .unwrap();
        assert!(s.id.starts_with("s_"));
        assert_eq!(s.kind, ConsoleThreadKind::Session);
        assert_eq!(s.agent_slug.as_str(), "helper");
        let b = ts
            .channel_binding(CONSOLE_CHANNEL_KIND, &s.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(b.agent_key, agent);
        assert_eq!(ts.console_sessions().await.unwrap(), vec![s.clone()]);
        assert!(ts.rename_console_session(&s.id, "Ops").await.unwrap());
        let s2 = ts.console_thread(&s.id).await.unwrap().unwrap();
        assert_eq!(s2.name.as_deref(), Some("Ops"));
    }

    #[tokio::test]
    async fn dm_is_unique_per_member_and_agent() {
        let (_s, ts, agent) = setup().await;
        let a = ts.console_dm("p1", agent).await.unwrap();
        let b = ts.console_dm("p1", agent).await.unwrap();
        let c = ts.console_dm("p2", agent).await.unwrap();
        assert_eq!(a.id, b.id);
        assert_ne!(a.id, c.id);
        assert!(a.id.starts_with("d_"));
        assert_eq!(a.person_id.as_deref(), Some("p1"));
        // DMs are not bindings and not sessions.
        assert!(ts.console_sessions().await.unwrap().is_empty());
        assert!(
            ts.channel_binding(CONSOLE_CHANNEL_KIND, &a.id)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn other_tenants_see_nothing() {
        let (store, ts, agent) = setup().await;
        let s = ts
            .create_console_session(agent, "S", "owner")
            .await
            .unwrap();
        ts.append_console_entry(&s.id, &human("hi")).await.unwrap();
        let other = store.operator().create_tenant("u", "x").await.unwrap();
        let os = store.tenant(other.id);
        assert!(os.console_thread(&s.id).await.unwrap().is_none());
        assert!(os.console_entries_tail(&s.id, 10).await.unwrap().is_empty());
        assert!(os.console_sessions().await.unwrap().is_empty());
        assert!(matches!(
            os.append_console_entry(&s.id, &human("x")).await,
            Err(StoreError::NotFound(_))
        ));
        assert!(!os.delete_console_session(&s.id).await.unwrap());
        assert!(!os.rename_console_session(&s.id, "y").await.unwrap());
        // An agent of another tenant cannot be used.
        assert!(matches!(
            os.create_console_session(agent, "S", "x").await,
            Err(StoreError::NotFound(_))
        ));
        assert!(matches!(
            os.console_dm("x", agent).await,
            Err(StoreError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn entries_get_consecutive_seqs() {
        let (_s, ts, agent) = setup().await;
        let s = ts
            .create_console_session(agent, "S", "owner")
            .await
            .unwrap();
        let mut tasks = Vec::new();
        for i in 0..10 {
            let ts = ts.clone();
            let id = s.id.clone();
            tasks.push(tokio::spawn(async move {
                ts.append_console_entry(&id, &human(&format!("m{i}")))
                    .await
                    .unwrap()
                    .seq
            }));
        }
        let mut seqs = Vec::new();
        for t in tasks {
            seqs.push(t.await.unwrap());
        }
        seqs.sort_unstable();
        assert_eq!(seqs, (1..=10).collect::<Vec<_>>());
        let after = ts.console_entries_after(&s.id, 7, 100).await.unwrap();
        assert_eq!(after.iter().map(|e| e.seq).collect::<Vec<_>>(), [8, 9, 10]);
        let tail = ts.console_entries_tail(&s.id, 2).await.unwrap();
        assert_eq!(tail.iter().map(|e| e.seq).collect::<Vec<_>>(), [9, 10]);
        assert!(
            ts.set_console_entry_status(&s.id, 9, ConsoleEntryStatus::Done)
                .await
                .unwrap()
        );
        let e = ts.console_entry(&s.id, 9).await.unwrap().unwrap();
        assert_eq!(e.status, Some(ConsoleEntryStatus::Done));
        assert_eq!(e.author_name.as_deref(), Some("Mei"));
        assert!(e.triggered);
    }

    async fn conversation_count(store: &Store) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM conversations WHERE channel_kind = 'console'")
            .fetch_one(store.pool())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn deleting_a_session_deletes_everything_of_it() {
        let (store, ts, agent) = setup().await;
        let s = ts
            .create_console_session(agent, "S", "owner")
            .await
            .unwrap();
        let keep = ts
            .create_console_session(agent, "K", "owner")
            .await
            .unwrap();
        ts.append_console_entry(&s.id, &human("hi")).await.unwrap();
        let a = ts.agent(agent).await.unwrap();
        let c = a
            .create_conversation(CONSOLE_CHANNEL_KIND, &s.id)
            .await
            .unwrap();
        a.supersede_conversation(c.id).await.unwrap();
        a.create_conversation(CONSOLE_CHANNEL_KIND, &s.id)
            .await
            .unwrap();
        a.create_conversation(CONSOLE_CHANNEL_KIND, &keep.id)
            .await
            .unwrap();
        assert!(ts.delete_console_session(&s.id).await.unwrap());
        assert!(ts.console_thread(&s.id).await.unwrap().is_none());
        assert!(ts.console_entries_tail(&s.id, 10).await.unwrap().is_empty());
        assert!(
            ts.channel_binding(CONSOLE_CHANNEL_KIND, &s.id)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(conversation_count(&store).await, 1);
        assert!(!ts.delete_console_session(&s.id).await.unwrap());
    }

    #[tokio::test]
    async fn deleting_the_agent_deletes_its_threads() {
        let (store, ts, agent) = setup().await;
        let s = ts
            .create_console_session(agent, "S", "owner")
            .await
            .unwrap();
        let d = ts.console_dm("owner", agent).await.unwrap();
        ts.append_console_entry(&d.id, &human("hi")).await.unwrap();
        ts.append_console_entry(&s.id, &human("hi")).await.unwrap();
        assert!(ts.delete_agent(agent).await.unwrap());
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM console_threads")
            .fetch_one(store.pool())
            .await
            .unwrap();
        let e: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM console_entries")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!((n, e), (0, 0));
    }

    #[tokio::test]
    async fn deleting_the_tenant_deletes_its_threads() {
        let (store, ts, agent) = setup().await;
        let s = ts
            .create_console_session(agent, "S", "owner")
            .await
            .unwrap();
        ts.append_console_entry(&s.id, &human("hi")).await.unwrap();
        ts.delete_tenant().await.unwrap();
        let e: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM console_entries")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(e, 0);
    }

    #[tokio::test]
    async fn removing_a_member_deletes_their_dms_only() {
        let (store, ts, agent) = setup().await;
        ts.add_member("ken", agents_core::TenantRole::Admin)
            .await
            .unwrap();
        let s = ts
            .create_console_session(agent, "S", "owner")
            .await
            .unwrap();
        let ken = ts.console_dm("ken", agent).await.unwrap();
        let mei = ts.console_dm("owner", agent).await.unwrap();
        let a = ts.agent(agent).await.unwrap();
        a.create_conversation(CONSOLE_CHANNEL_KIND, &ken.id)
            .await
            .unwrap();
        a.create_conversation(CONSOLE_CHANNEL_KIND, &mei.id)
            .await
            .unwrap();
        let mut said = human("from ken");
        said.author_person = Some("ken".into());
        said.author_name = Some("Ken".into());
        ts.append_console_entry(&s.id, &said).await.unwrap();
        ts.append_console_entry(&ken.id, &said).await.unwrap();
        assert!(ts.remove_member("ken").await.unwrap());
        assert!(ts.console_thread(&ken.id).await.unwrap().is_none());
        assert!(ts.console_thread(&mei.id).await.unwrap().is_some());
        assert_eq!(conversation_count(&store).await, 1);
        let kept = ts.console_entries_tail(&s.id, 10).await.unwrap();
        assert_eq!(kept[0].author_name.as_deref(), Some("Ken"));
    }

    #[tokio::test]
    async fn stale_working_entries_fail() {
        let (store, ts, agent) = setup().await;
        let d = ts.console_dm("owner", agent).await.unwrap();
        ts.append_console_entry(&d.id, &human("hi")).await.unwrap();
        let later = Utc::now() + chrono::Duration::seconds(5);
        assert_eq!(
            store
                .operator()
                .fail_stale_console_entries(later)
                .await
                .unwrap(),
            1
        );
        let e = ts.console_entry(&d.id, 1).await.unwrap().unwrap();
        assert_eq!(e.status, Some(ConsoleEntryStatus::Failed));
    }

    #[test]
    fn kind_of_id() {
        assert_eq!(
            ConsoleThreadKind::of_id("s_abc"),
            Some(ConsoleThreadKind::Session)
        );
        assert_eq!(
            ConsoleThreadKind::of_id("d_abc"),
            Some(ConsoleThreadKind::Dm)
        );
        assert_eq!(ConsoleThreadKind::of_id("sched:1"), None);
    }
}
