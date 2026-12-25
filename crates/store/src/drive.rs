//! Google Drive state, scoped by agent: the allow-list of accessible files.

use chrono::{DateTime, Utc};

use crate::agents::AgentStore;
use crate::{Result, StoreError, now};

/// How a file entered an agent's allow-list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveFileSource {
    /// Selected by a user in the Google Picker.
    Picked,
    /// Created by the agent through the connector.
    Created,
}

impl DriveFileSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::Picked => "picked",
            Self::Created => "created",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        match s {
            "picked" => Ok(Self::Picked),
            "created" => Ok(Self::Created),
            other => Err(StoreError::Corrupt(format!(
                "unknown drive file source {other:?}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveFile {
    pub file_id: String,
    pub name: String,
    pub mime_type: String,
    pub source: DriveFileSource,
    pub added_at: DateTime<Utc>,
    /// Whether the platform set "anyone with the link" on the file
    /// (gdrive-share-link D4). Not synced with Drive.
    pub link_shared: bool,
}

/// Drive's MIME type for folders.
const FOLDER_MIME: &str = "application/vnd.google-apps.folder";

/// Which kinds of allow-list entries a query returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DriveKindFilter {
    #[default]
    All,
    /// Everything but folders.
    File,
    Folder,
}

/// Order of an allow-list query. Ties break on the file id, in the same
/// direction, so pages never overlap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DriveSort {
    /// Newest first.
    #[default]
    AddedDesc,
    AddedAsc,
    /// By name, ASCII letters case-insensitively.
    NameAsc,
    NameDesc,
}

impl DriveSort {
    fn order_by(self) -> &'static str {
        match self {
            Self::AddedDesc => " ORDER BY added_at DESC, file_id DESC",
            Self::AddedAsc => " ORDER BY added_at ASC, file_id ASC",
            Self::NameAsc => " ORDER BY name COLLATE NOCASE ASC, file_id ASC",
            Self::NameDesc => " ORDER BY name COLLATE NOCASE DESC, file_id DESC",
        }
    }
}

/// Conditions narrowing an agent's allow-list.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DriveFileFilter {
    /// Entries whose name contains this text (ASCII letters
    /// case-insensitively; `%` and `_` match literally). `None` or empty
    /// matches everything.
    pub name_contains: Option<String>,
    pub kind: DriveKindFilter,
}

/// One page of an agent's allow-list.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DriveFileQuery {
    pub filter: DriveFileFilter,
    pub sort: DriveSort,
    pub limit: u32,
    pub offset: u64,
}

/// `s` with the `LIKE` wildcards and the escape character escaped by `\`.
fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[derive(sqlx::FromRow)]
struct DriveFileRow {
    file_id: String,
    name: String,
    mime_type: String,
    source: String,
    added_at: DateTime<Utc>,
    link_shared: bool,
}

impl TryFrom<DriveFileRow> for DriveFile {
    type Error = StoreError;
    fn try_from(r: DriveFileRow) -> Result<Self> {
        Ok(Self {
            source: DriveFileSource::parse(&r.source)?,
            file_id: r.file_id,
            name: r.name,
            mime_type: r.mime_type,
            added_at: r.added_at,
            link_shared: r.link_shared,
        })
    }
}

impl AgentStore {
    /// Adds a file to `agent`'s allow-list. Re-adding an existing file
    /// refreshes its name and MIME type but keeps its original source and
    /// `added_at`.
    pub async fn add_drive_file(
        &self,
        file_id: &str,
        name: &str,
        mime_type: &str,
        source: DriveFileSource,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO drive_files (tenant_id, agent_key, file_id, name, mime_type, source, added_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT (agent_key, file_id) DO UPDATE SET
                name = excluded.name,
                mime_type = excluded.mime_type",
        )
        .bind(&self.tid)
            .bind(&self.akey)
        .bind(file_id)
        .bind(name)
        .bind(mime_type)
        .bind(source.as_str())
        .bind(now())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// `agent`'s allow-list, oldest first.
    pub async fn list_drive_files(&self) -> Result<Vec<DriveFile>> {
        sqlx::query_as::<_, DriveFileRow>(
            "SELECT file_id, name, mime_type, source, added_at, link_shared FROM drive_files
             WHERE tenant_id = ? AND agent_key = ? ORDER BY added_at, file_id",
        )
        .bind(&self.tid)
        .bind(&self.akey)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(DriveFile::try_from)
        .collect()
    }

    /// Appends `filter`'s conditions to a query over this agent's list.
    fn push_drive_filter(
        &self,
        q: &mut sqlx::QueryBuilder<sqlx::Sqlite>,
        filter: &DriveFileFilter,
    ) {
        q.push(" WHERE tenant_id = ")
            .push_bind(&self.tid)
            .push(" AND agent_key = ")
            .push_bind(&self.akey);
        if let Some(text) = filter.name_contains.as_deref().filter(|t| !t.is_empty()) {
            q.push(" AND name LIKE ")
                .push_bind(format!("%{}%", escape_like(text)))
                .push(" ESCAPE '\\'");
        }
        match filter.kind {
            DriveKindFilter::All => {}
            DriveKindFilter::File => {
                q.push(" AND mime_type <> ").push_bind(FOLDER_MIME);
            }
            DriveKindFilter::Folder => {
                q.push(" AND mime_type = ").push_bind(FOLDER_MIME);
            }
        }
    }

    /// How many entries of this agent's list match `filter`.
    pub async fn count_drive_files(&self, filter: &DriveFileFilter) -> Result<u64> {
        let mut q = sqlx::QueryBuilder::<sqlx::Sqlite>::new("SELECT COUNT(*) FROM drive_files");
        self.push_drive_filter(&mut q, filter);
        let n: i64 = q.build_query_scalar().fetch_one(&self.pool).await?;
        Ok(u64::try_from(n).unwrap_or(0))
    }

    /// One page of this agent's list matching `query`'s filter, in its
    /// order. [`list_drive_files`](Self::list_drive_files) stays the full
    /// list the Drive tools see.
    pub async fn query_drive_files(&self, query: &DriveFileQuery) -> Result<Vec<DriveFile>> {
        let mut q = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "SELECT file_id, name, mime_type, source, added_at, link_shared FROM drive_files",
        );
        self.push_drive_filter(&mut q, &query.filter);
        q.push(query.sort.order_by())
            .push(" LIMIT ")
            .push_bind(i64::from(query.limit))
            .push(" OFFSET ")
            .push_bind(i64::try_from(query.offset).unwrap_or(i64::MAX));
        let rows: Vec<DriveFileRow> = q.build_query_as().fetch_all(&self.pool).await?;
        rows.into_iter().map(DriveFile::try_from).collect()
    }

    pub async fn drive_file(&self, file_id: &str) -> Result<Option<DriveFile>> {
        sqlx::query_as::<_, DriveFileRow>(
            "SELECT file_id, name, mime_type, source, added_at, link_shared FROM drive_files
             WHERE tenant_id = ? AND agent_key = ? AND file_id = ?",
        )
        .bind(&self.tid)
        .bind(&self.akey)
        .bind(file_id)
        .fetch_optional(&self.pool)
        .await?
        .map(DriveFile::try_from)
        .transpose()
    }

    /// Records whether the platform set link sharing on `file_id`
    /// (gdrive-share-link D4). Returns false if the file is not in this
    /// agent's list.
    pub async fn set_drive_file_link_shared(&self, file_id: &str, shared: bool) -> Result<bool> {
        let done = sqlx::query(
            "UPDATE drive_files SET link_shared = ?
             WHERE tenant_id = ? AND agent_key = ? AND file_id = ?",
        )
        .bind(shared)
        .bind(&self.tid)
        .bind(&self.akey)
        .bind(file_id)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Whether `file_id` is in `agent`'s allow-list.
    pub async fn contains_drive_file(&self, file_id: &str) -> Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM drive_files WHERE tenant_id = ? AND agent_key = ? AND file_id = ?)",
        )
        .bind(&self.tid)
            .bind(&self.akey)
        .bind(file_id)
        .fetch_one(&self.pool)
        .await?)
    }

    /// Removes `file_ids` from this agent's allow-list (connectors-to-console
    /// D5). Ids that are not in this agent's list — including other agents'
    /// files — are ignored. Returns how many entries were removed.
    pub async fn remove_drive_files(&self, file_ids: &[String]) -> Result<u64> {
        let mut removed = 0;
        for id in file_ids {
            removed += sqlx::query(
                "DELETE FROM drive_files WHERE tenant_id = ? AND agent_key = ? AND file_id = ?",
            )
            .bind(&self.tid)
            .bind(&self.akey)
            .bind(id)
            .execute(&self.pool)
            .await?
            .rows_affected();
        }
        Ok(removed)
    }

    /// Clears `agent`'s allow-list. Returns how many entries were removed.
    pub async fn remove_all_drive_files(&self) -> Result<u64> {
        let done = sqlx::query("DELETE FROM drive_files WHERE tenant_id = ? AND agent_key = ?")
            .bind(&self.tid)
            .bind(&self.akey)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Adds `(file_id, name, mime, added_at seconds)` entries to `a`.
    async fn seed(a: &AgentStore, entries: &[(&str, &str, &str, i64)]) {
        for (id, name, mime, secs) in entries {
            a.add_drive_file(id, name, mime, DriveFileSource::Picked)
                .await
                .unwrap();
            let at = DateTime::<Utc>::from_timestamp(1_700_000_000 + secs, 0).unwrap();
            sqlx::query("UPDATE drive_files SET added_at = ? WHERE agent_key = ? AND file_id = ?")
                .bind(at)
                .bind(&a.akey)
                .bind(id)
                .execute(&a.pool)
                .await
                .unwrap();
        }
    }

    fn query(name: Option<&str>, kind: DriveKindFilter, sort: DriveSort) -> DriveFileQuery {
        DriveFileQuery {
            filter: DriveFileFilter {
                name_contains: name.map(str::to_owned),
                kind,
            },
            sort,
            limit: 100,
            offset: 0,
        }
    }

    async fn ids(a: &AgentStore, q: &DriveFileQuery) -> Vec<String> {
        a.query_drive_files(q)
            .await
            .unwrap()
            .into_iter()
            .map(|f| f.file_id)
            .collect()
    }

    const DOC: &str = "application/pdf";

    #[tokio::test]
    async fn query_searches_names_literally_and_case_insensitively() {
        let (_store, a) = crate::test_util::agent("a").await;
        seed(
            &a,
            &[
                ("f1", "週報表.xlsx", DOC, 1),
                ("f2", "Monthly Report", DOC, 2),
                ("f3", "會議紀錄", DOC, 3),
                ("f4", "100%_done", DOC, 4),
                ("f5", "100 done", DOC, 5),
                ("f6", r"a\b", DOC, 6),
            ],
        )
        .await;
        let all = DriveKindFilter::All;
        let sort = DriveSort::AddedAsc;
        assert_eq!(ids(&a, &query(Some("report"), all, sort)).await, ["f2"]);
        assert_eq!(ids(&a, &query(Some("REPORT"), all, sort)).await, ["f2"]);
        assert_eq!(ids(&a, &query(Some("報表"), all, sort)).await, ["f1"]);
        assert_eq!(ids(&a, &query(Some("%_"), all, sort)).await, ["f4"]);
        assert_eq!(ids(&a, &query(Some("_"), all, sort)).await, ["f4"]);
        assert_eq!(ids(&a, &query(Some(r"\"), all, sort)).await, ["f6"]);
        assert_eq!(ids(&a, &query(Some(""), all, sort)).await.len(), 6);
        let filter = DriveFileFilter {
            name_contains: Some("100".into()),
            kind: all,
        };
        assert_eq!(a.count_drive_files(&filter).await.unwrap(), 2);
        assert_eq!(
            a.count_drive_files(&DriveFileFilter::default())
                .await
                .unwrap(),
            6
        );
    }

    #[tokio::test]
    async fn query_filters_kinds() {
        let (_store, a) = crate::test_util::agent("a").await;
        seed(
            &a,
            &[
                ("f1", "報表 A", DOC, 1),
                ("d1", "報表資料夾", FOLDER_MIME, 2),
                ("f2", "其他", "text/csv", 3),
            ],
        )
        .await;
        let sort = DriveSort::AddedAsc;
        assert_eq!(
            ids(&a, &query(None, DriveKindFilter::Folder, sort)).await,
            ["d1"]
        );
        assert_eq!(
            ids(&a, &query(None, DriveKindFilter::File, sort)).await,
            ["f1", "f2"]
        );
        assert_eq!(
            ids(&a, &query(Some("報表"), DriveKindFilter::File, sort)).await,
            ["f1"]
        );
        let filter = DriveFileFilter {
            name_contains: None,
            kind: DriveKindFilter::Folder,
        };
        assert_eq!(a.count_drive_files(&filter).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn query_sorts_with_stable_ties() {
        let (_store, a) = crate::test_util::agent("a").await;
        // f2 and f3 share a timestamp; f3 and f4 share a name modulo case.
        seed(
            &a,
            &[
                ("f1", "banana", DOC, 1),
                ("f3", "Cherry", DOC, 2),
                ("f2", "apple", DOC, 2),
                ("f4", "cherry", DOC, 3),
            ],
        )
        .await;
        let all = DriveKindFilter::All;
        assert_eq!(
            ids(&a, &query(None, all, DriveSort::AddedDesc)).await,
            ["f4", "f3", "f2", "f1"]
        );
        assert_eq!(
            ids(&a, &query(None, all, DriveSort::AddedAsc)).await,
            ["f1", "f2", "f3", "f4"]
        );
        assert_eq!(
            ids(&a, &query(None, all, DriveSort::NameAsc)).await,
            ["f2", "f1", "f3", "f4"]
        );
        assert_eq!(
            ids(&a, &query(None, all, DriveSort::NameDesc)).await,
            ["f4", "f3", "f1", "f2"]
        );
        // The Drive tools' list keeps its oldest-first order.
        let listed: Vec<String> = a
            .list_drive_files()
            .await
            .unwrap()
            .into_iter()
            .map(|f| f.file_id)
            .collect();
        assert_eq!(listed, ["f1", "f2", "f3", "f4"]);
    }

    #[tokio::test]
    async fn query_pages_without_overlap() {
        let (_store, a) = crate::test_util::agent("a").await;
        let entries: Vec<(String, i64)> = (0..7)
            .map(|i| (format!("f{i}"), i64::from(i / 3)))
            .collect();
        let refs: Vec<(&str, &str, &str, i64)> = entries
            .iter()
            .map(|(id, secs)| (id.as_str(), "x", DOC, *secs))
            .collect();
        seed(&a, &refs).await;
        let mut seen = Vec::new();
        for page in 0..3 {
            let q = DriveFileQuery {
                limit: 3,
                offset: page * 3,
                ..DriveFileQuery::default()
            };
            seen.extend(ids(&a, &q).await);
        }
        assert_eq!(seen, ["f6", "f5", "f4", "f3", "f2", "f1", "f0"]);
    }

    #[tokio::test]
    async fn query_is_scoped_to_the_agent_and_tenant() {
        let store = crate::Store::open_in_memory().await.unwrap();
        let t1 = store.operator().create_tenant("t1", "owner").await.unwrap();
        let t2 = store.operator().create_tenant("t2", "owner").await.unwrap();
        let mut agents = Vec::new();
        for (tenant, slug) in [(&t1, "a"), (&t1, "b"), (&t2, "a")] {
            let ts = store.tenant(tenant.id);
            let record = ts
                .create_agent(crate::test_util::definition(slug))
                .await
                .unwrap();
            agents.push(ts.agent(record.key).await.unwrap());
        }
        seed(&agents[0], &[("fa", "報表 A", DOC, 1)]).await;
        seed(&agents[1], &[("fb", "報表 B", DOC, 1)]).await;
        seed(&agents[2], &[("fc", "報表 C", DOC, 1)]).await;
        let q = query(Some("報表"), DriveKindFilter::All, DriveSort::AddedDesc);
        assert_eq!(ids(&agents[0], &q).await, ["fa"]);
        assert_eq!(agents[0].count_drive_files(&q.filter).await.unwrap(), 1);
        assert_eq!(
            agents[0]
                .count_drive_files(&DriveFileFilter::default())
                .await
                .unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn drive_file_allow_list() {
        let (_store, a) = crate::test_util::agent("a").await;

        assert!(!a.contains_drive_file("f1").await.unwrap());
        a.add_drive_file("f1", "Doc", "application/pdf", DriveFileSource::Picked)
            .await
            .unwrap();
        a.add_drive_file("f2", "Sheet", "text/csv", DriveFileSource::Created)
            .await
            .unwrap();
        // Re-adding updates metadata but keeps the original source.
        a.add_drive_file("f1", "Doc v2", "application/pdf", DriveFileSource::Created)
            .await
            .unwrap();

        assert!(a.contains_drive_file("f1").await.unwrap());
        let f1 = a.drive_file("f1").await.unwrap().unwrap();
        assert_eq!(f1.name, "Doc v2");
        assert_eq!(f1.source, DriveFileSource::Picked);
        assert_eq!(a.list_drive_files().await.unwrap().len(), 2);

        assert_eq!(a.remove_all_drive_files().await.unwrap(), 2);
        assert!(a.list_drive_files().await.unwrap().is_empty());
        assert!(!a.contains_drive_file("f1").await.unwrap());
    }

    #[tokio::test]
    async fn link_shared_defaults_off_and_is_scoped_to_the_agent() {
        let (_store, a) = crate::test_util::agent("a").await;
        a.add_drive_file("f1", "Doc", "text/plain", DriveFileSource::Created)
            .await
            .unwrap();
        assert!(!a.drive_file("f1").await.unwrap().unwrap().link_shared);

        assert!(a.set_drive_file_link_shared("f1", true).await.unwrap());
        assert!(a.drive_file("f1").await.unwrap().unwrap().link_shared);
        assert!(a.list_drive_files().await.unwrap()[0].link_shared);
        // Re-adding keeps the flag.
        a.add_drive_file("f1", "Doc 2", "text/plain", DriveFileSource::Created)
            .await
            .unwrap();
        assert!(a.drive_file("f1").await.unwrap().unwrap().link_shared);

        assert!(a.set_drive_file_link_shared("f1", false).await.unwrap());
        assert!(!a.drive_file("f1").await.unwrap().unwrap().link_shared);
        assert!(!a.set_drive_file_link_shared("nope", true).await.unwrap());
    }

    #[tokio::test]
    async fn remove_selected_files_only_touches_this_agent() {
        let (store, a) = crate::test_util::agent("a").await;
        let tenant = store.operator().create_tenant("t2", "owner").await.unwrap();
        let ts = store.tenant(tenant.id);
        let record = ts
            .create_agent(crate::test_util::definition("b"))
            .await
            .unwrap();
        let b = ts.agent(record.key).await.unwrap();
        for id in ["f1", "f2", "f3"] {
            a.add_drive_file(id, id, "text/plain", DriveFileSource::Picked)
                .await
                .unwrap();
        }
        b.add_drive_file("f2", "f2", "text/plain", DriveFileSource::Picked)
            .await
            .unwrap();
        b.add_drive_file("fb", "fb", "text/plain", DriveFileSource::Picked)
            .await
            .unwrap();

        // f2 is removed for `a` only; `fb` (b's) and `nope` are ignored.
        let removed = a
            .remove_drive_files(&["f2".into(), "fb".into(), "nope".into(), "f3".into()])
            .await
            .unwrap();
        assert_eq!(removed, 2);
        let left: Vec<String> = a
            .list_drive_files()
            .await
            .unwrap()
            .into_iter()
            .map(|f| f.file_id)
            .collect();
        assert_eq!(left, ["f1"]);
        assert!(b.contains_drive_file("f2").await.unwrap());
        assert!(b.contains_drive_file("fb").await.unwrap());
        assert_eq!(a.remove_drive_files(&[]).await.unwrap(), 0);
    }
}
