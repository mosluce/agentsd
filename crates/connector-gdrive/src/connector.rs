//! The Drive operations behind the `gdrive_*` tools, scoped to the calling
//! agent's allow-list and credential.

use std::sync::Arc;

use agents_core::AgentSpec;
use agents_core::connector::{GoogleSetting, ToolDef, ToolError, ToolResult, console_setting_hint};
use agents_store::{AgentStore, DriveFile, DriveFileSource, StoreError};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::Inner;
use crate::drive_api::{
    FileMeta, GOOGLE_DOC, GOOGLE_FOLDER, GOOGLE_SHEET, GOOGLE_SLIDES, a1_sheet, download_name,
    export_mime, google_target, is_google_apps, is_textual, mime_for_name, office_export,
    upload_media_type,
};
use crate::edit::{self, Edit};
use crate::scoped::{self, Scope, Source, Unit};
use crate::settings::CONNECTOR_ID;
use crate::sharing::{LinkSharing, SharedFile, drive_link};
use crate::tokens::TokenError;

const DEFAULT_MIME: &str = "text/plain";
const MAX_NAME_LEN: usize = 255;
/// Most sub-folders one `folder_path` may name (design D5).
const MAX_FOLDER_DEPTH: usize = 5;

pub(crate) fn is_folder(mime: &str) -> bool {
    mime == GOOGLE_FOLDER
}

/// Splits `folder_path` into folder names: outer `/` ignored, each segment
/// trimmed and 1-255 bytes, never `.` or `..`, at most `MAX_FOLDER_DEPTH`.
/// An empty path means "no sub-folders".
fn folder_segments(path: &str) -> Result<Vec<String>, ToolError> {
    let path = path.trim().trim_matches('/');
    if path.is_empty() {
        return Ok(Vec::new());
    }
    let segs: Vec<String> = path.split('/').map(|s| s.trim().to_owned()).collect();
    if segs.len() > MAX_FOLDER_DEPTH {
        return Err(ToolError::InvalidArguments(format!(
            "`folder_path` may have at most {MAX_FOLDER_DEPTH} folders"
        )));
    }
    for s in &segs {
        if s.is_empty() || s.len() > MAX_NAME_LEN || s == "." || s == ".." {
            return Err(ToolError::InvalidArguments(format!(
                "`folder_path` folder names must be 1-{MAX_NAME_LEN} bytes and not `.` or `..`"
            )));
        }
    }
    Ok(segs)
}

/// Drive operations for agents. Every call acts strictly for the agent given
/// by the tool context and only on files in that agent's allow-list.
pub struct GdriveConnector {
    inner: Arc<Inner>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    file_id: String,
    /// Google Sheets only: sheet (tab) title; the first sheet by default.
    #[serde(default)]
    sheet: Option<String>,
    /// Google Sheets only: A1 range inside the sheet, without a sheet name.
    #[serde(default)]
    range: Option<String>,
    #[serde(default)]
    offset: Option<u64>,
    #[serde(default)]
    limit: Option<u64>,
    #[serde(default, rename = "match")]
    matches: Option<Keywords>,
}

/// `match`: one keyword or several.
#[derive(Deserialize)]
#[serde(
    untagged,
    expecting = "`match` must be a keyword string or an array of keyword strings"
)]
enum Keywords {
    One(String),
    Many(Vec<String>),
}

impl ReadArgs {
    /// Checks the scoping parameters (gdrive-scoped-reads D4) before any
    /// Google request; whether the file is a spreadsheet is only known
    /// from its metadata and checked later.
    fn scope(&self) -> Result<Scope, ToolError> {
        let invalid = |m: &str| Err(ToolError::InvalidArguments(m.to_owned()));
        if self.sheet.as_deref().is_some_and(|s| s.trim().is_empty()) {
            return invalid("`sheet` must be a sheet name (see describe_file)");
        }
        if let Some(range) = self.range.as_deref() {
            if range.trim().is_empty() {
                return invalid("`range` must be an A1 range such as A1:F200");
            }
            if range.contains('!') {
                return invalid(
                    "`range` is an A1 range inside one sheet, such as A1:F200, without a \
                     sheet name; pass the sheet name as `sheet`",
                );
            }
            if self.offset.is_some() || self.limit.is_some() {
                return invalid(
                    "`range` cannot be combined with `offset`/`limit`: use `range` alone \
                     (e.g. A200:F249), or `offset`/`limit` (sheet row numbers) alone",
                );
            }
        }
        let positive = |name: &str, v: Option<u64>| -> Result<Option<usize>, ToolError> {
            match v {
                Some(0) => Err(ToolError::InvalidArguments(format!(
                    "`{name}` must be at least 1 (rows and lines are numbered from 1)"
                ))),
                Some(n) => Ok(Some(usize::try_from(n).unwrap_or(usize::MAX))),
                None => Ok(None),
            }
        };
        let offset = positive("offset", self.offset)?;
        let limit = positive("limit", self.limit)?;
        let matches = match &self.matches {
            None => Vec::new(),
            Some(Keywords::One(k)) => vec![k.clone()],
            Some(Keywords::Many(ks)) => ks.clone(),
        };
        if self.matches.is_some() && (matches.is_empty() || matches.iter().any(|k| k.is_empty())) {
            return invalid("`match` needs one or more non-empty keywords");
        }
        Ok(Scope {
            offset,
            limit,
            matches,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DescribeArgs {
    file_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateArgs {
    name: String,
    content: String,
    #[serde(default)]
    mime_type: Option<String>,
    #[serde(default)]
    folder_id: Option<String>,
    #[serde(default)]
    folder_path: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateArgs {
    file_id: String,
    content: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RenameArgs {
    file_id: String,
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditArgs {
    file_id: String,
    edits: Vec<EditArg>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditArg {
    old_text: String,
    new_text: String,
    #[serde(default)]
    replace_all: bool,
}

/// Most edits one `edit_file` call may carry.
const MAX_EDITS: usize = 50;

impl EditArgs {
    /// Checks the edit list before any Google request.
    fn edits(&self) -> Result<Vec<Edit>, ToolError> {
        if self.edits.is_empty() || self.edits.len() > MAX_EDITS {
            return Err(ToolError::InvalidArguments(format!(
                "`edits` needs 1-{MAX_EDITS} edits"
            )));
        }
        if let Some(i) = self.edits.iter().position(|e| e.old_text.is_empty()) {
            return Err(ToolError::InvalidArguments(format!(
                "edit {}: `old_text` is empty; give the exact text to replace",
                i + 1
            )));
        }
        Ok(self
            .edits
            .iter()
            .map(|e| Edit {
                old_text: e.old_text.clone(),
                new_text: e.new_text.clone(),
                replace_all: e.replace_all,
            })
            .collect())
    }
}

/// Input of `download_file`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DownloadArgs {
    pub file_id: String,
    #[serde(default)]
    pub path: Option<String>,
}

/// Input of `upload_file`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UploadArgs {
    pub path: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub folder_id: Option<String>,
    #[serde(default)]
    pub folder_path: Option<String>,
    #[serde(default)]
    pub convert_to_google: bool,
    /// Replace the content of this accessible file instead of creating one.
    #[serde(default)]
    pub file_id: Option<String>,
}

/// A downloaded file, ready to be written to the workspace.
pub(crate) struct Download {
    pub bytes: Vec<u8>,
    /// Where to save it: the requested path or the default one.
    pub path: String,
    pub meta: FileMeta,
    /// Office type a Google file was exported as.
    pub exported_as: Option<&'static str>,
}

/// An upload whose local checks passed; finished with the file's bytes.
pub(crate) struct UploadPlan {
    spec: AgentSpec,
    store: AgentStore,
    name: String,
    media: String,
    target: String,
    /// Allow-list entry whose content is replaced.
    replace: Option<DriveFile>,
    folder: Option<(String, String)>,
    segments: Vec<String>,
}

/// A file created by [`GdriveConnector::create_new`].
pub(crate) struct NewFile {
    pub file: FileMeta,
    /// The folder it was created in (`(id, name)`), `None` = root.
    pub folder: Option<(String, String)>,
    /// Folders created on the way (`{ id, name }`).
    pub created_folders: Vec<Value>,
    pub sharing: LinkSharing,
}

/// Directory under which downloads are saved by default.
const DOWNLOAD_DIR: &str = "/workspace/drive";

pub(crate) fn parse<T: serde::de::DeserializeOwned>(args: Value) -> Result<T, ToolError> {
    // Models may omit arguments entirely for parameterless tools.
    let args = if args.is_null() { json!({}) } else { args };
    serde_json::from_value(args).map_err(|e| ToolError::InvalidArguments(e.to_string()))
}

pub(crate) fn store_error(e: StoreError) -> ToolError {
    tracing::error!(error = %e, "store error in gdrive connector");
    ToolError::Other("internal storage error".into())
}

/// A file in tool results: id, name, type, its Drive `link` and `sharing`
/// (plus `sharing_note` when private) (gdrive-share-link D3).
fn file_json(f: &FileMeta, sharing: LinkSharing) -> Value {
    SharedFile {
        id: f.id.clone(),
        name: f.name.clone(),
        mime_type: f.mime_type.clone(),
        link: drive_link(&f.id),
        sharing,
    }
    .to_json()
}

/// How a file type is named in read summaries and errors.
fn kind_label(mime: &str) -> String {
    match mime {
        GOOGLE_SHEET => "a Google Sheet".into(),
        GOOGLE_DOC => "a Google Doc".into(),
        GOOGLE_SLIDES => "Google Slides".into(),
        "" => "a file of unknown type".into(),
        m => m.to_owned(),
    }
}

/// First summary line of a read: name, type and last modification.
fn file_line(meta: &FileMeta) -> String {
    let kind = match meta.mime_type.as_str() {
        GOOGLE_SHEET => "Google Sheet",
        GOOGLE_DOC => "Google Doc",
        GOOGLE_SLIDES => "Google Slides",
        "" => "unknown type",
        m => m,
    };
    match meta.modified_time.as_deref() {
        Some(t) => format!("File: {} ({kind}) · modified {t}", meta.name),
        None => format!("File: {} ({kind})", meta.name),
    }
}

/// Types `describe_file` reports as binary without downloading them.
fn known_binary(mime: &str) -> bool {
    use crate::drive_api::{DOCX, OCTET_STREAM, PPTX, XLSX};
    ["image/", "audio/", "video/", "font/"]
        .iter()
        .any(|p| mime.starts_with(p))
        || [
            XLSX,
            DOCX,
            PPTX,
            OCTET_STREAM,
            "application/pdf",
            "application/zip",
            "application/gzip",
            "application/vnd.ms-excel",
            "application/msword",
            "application/vnd.ms-powerpoint",
        ]
        .contains(&mime)
}

/// Folders have no content to read or replace; refused before any request.
/// The message says what to do instead, so the model does not probe the
/// folder by other means (e.g. creating test files in it).
fn reject_folder(entry: &DriveFile, op: &str) -> Result<(), ToolError> {
    if is_folder(&entry.mime_type) {
        return Err(ToolError::InvalidArguments(format!(
            "`{id}` is a folder (`{name}`); {op} only works on files, and a folder's \
             contents are never listed. The folder is in this agent's accessible files, so \
             use it directly: pass it as folder_id to create_file or upload_file to save a \
             file in it (if it was removed from Drive, that call reports it). Do not create \
             test files to check whether a folder exists. list_files shows every file and \
             folder this agent can access.",
            id = entry.file_id,
            name = entry.name,
        )));
    }
    Ok(())
}

fn render(v: &Value) -> ToolResult {
    ToolResult {
        text: serde_json::to_string_pretty(v).expect("JSON values serialize"),
    }
}

impl GdriveConnector {
    pub(crate) fn new(inner: Arc<Inner>) -> Self {
        Self { inner }
    }

    pub(crate) fn inner(&self) -> &Inner {
        &self.inner
    }

    /// [`Self::ensure_connected`] with the console hint on errors.
    pub(crate) async fn connected_store(&self, spec: &AgentSpec) -> Result<AgentStore, ToolError> {
        self.ensure_connected(spec)
            .await
            .map_err(|e| with_console_hint(spec, e, GoogleSetting::ConnectDrive))
    }

    /// Local checks only (no Google request): the connector is enabled for
    /// the agent, the agent exists in its tenant and has a stored
    /// credential. Returns the agent's own store, the only way the other
    /// operations reach credentials and the allow-list.
    async fn ensure_connected(&self, agent: &AgentSpec) -> Result<AgentStore, ToolError> {
        if !agent.has_connector(CONNECTOR_ID) {
            return Err(ToolError::NotAuthorized(
                "Google Drive is not enabled for this agent".into(),
            ));
        }
        let store = self
            .inner
            .agent_store(agent.tenant_id, agent.key)
            .await
            .map_err(store_error)?
            .ok_or_else(|| ToolError::NotAuthorized("this agent no longer exists".into()))?;
        if !store.has_drive_credential().await.map_err(store_error)? {
            return Err(TokenError::NotConnected.into());
        }
        Ok(store)
    }

    /// The allow-list entry for `file_id`, or `ResourceNotAuthorized`.
    async fn allowed(&self, agent: &AgentStore, file_id: &str) -> Result<DriveFile, ToolError> {
        agent
            .drive_file(file_id)
            .await
            .map_err(store_error)?
            .ok_or_else(|| {
                ToolError::ResourceNotAuthorized(format!(
                    "file `{file_id}` is not in this agent's accessible files"
                ))
            })
    }

    /// Largest file read, created, updated, downloaded or uploaded.
    pub(crate) fn max_file_bytes(&self) -> usize {
        self.inner.settings.max_file_bytes
    }

    fn check_size(&self, content: &str) -> Result<(), ToolError> {
        let cap = self.inner.settings.max_file_bytes;
        if content.len() > cap {
            return Err(ToolError::InvalidArguments(format!(
                "content is larger than the {cap}-byte limit"
            )));
        }
        Ok(())
    }

    async fn list_files(&self, agent: &AgentStore) -> Result<ToolResult, ToolError> {
        let files = agent.list_drive_files().await.map_err(store_error)?;
        let files: Vec<Value> = files
            .iter()
            .map(|f| {
                json!({
                    "id": f.file_id,
                    "name": f.name,
                    "mime_type": f.mime_type,
                    "kind": if is_folder(&f.mime_type) { "folder" } else { "file" },
                    "source": match f.source {
                        DriveFileSource::Picked => "picked",
                        DriveFileSource::Created => "created",
                    },
                    // The link sharing the platform set (gdrive-share-link D3/D4).
                    "sharing": LinkSharing::recorded(f.link_shared).as_str(),
                })
            })
            .collect();
        Ok(render(&json!({ "files": files })))
    }

    /// Spreadsheets through the Sheets API, other files as text; then
    /// scoped, capped and rendered platform-side (gdrive-scoped-reads D1-D5).
    async fn read_file(
        &self,
        agent: &AgentStore,
        args: ReadArgs,
        scope: Scope,
    ) -> Result<ToolResult, ToolError> {
        let entry = self.allowed(agent, &args.file_id).await?;
        reject_folder(&entry, "read_file")?;
        let meta = self.inner.file_metadata(agent, &args.file_id).await?;
        let max_chars = self.inner.settings.max_read_chars;
        let mut intro = vec![file_line(&meta)];
        if meta.mime_type != GOOGLE_SHEET {
            if args.sheet.is_some() || args.range.is_some() {
                return Err(ToolError::InvalidArguments(format!(
                    "`sheet` and `range` only apply to Google Sheets, and `{}` is {}; use \
                     `offset`/`limit` (line numbers) or `match` instead",
                    meta.id,
                    kind_label(&meta.mime_type)
                )));
            }
            let text = self.inner.file_text(agent, &meta).await?;
            let rows = scoped::text_rows(&text);
            let sel = scoped::select(&rows, false, &scope, max_chars);
            let source = Source {
                intro,
                unit: Unit::Line,
                range: None,
                max_chars,
            };
            return Ok(ToolResult {
                text: scoped::render(&source, &scope, &sel),
            });
        }
        let titles = self.inner.sheet_titles(agent, &meta.id).await?;
        let sheet = match args.sheet.as_deref() {
            Some(name) => titles.iter().find(|t| *t == name).ok_or_else(|| {
                ToolError::InvalidArguments(format!(
                    "sheet `{name}` does not exist in this spreadsheet; its sheets are: {}",
                    titles.join(", ")
                ))
            })?,
            None => titles
                .first()
                .ok_or_else(|| ToolError::Other("this spreadsheet has no sheets to read".into()))?,
        };
        let range = args.range.as_deref().map(str::trim);
        let a1 = match range {
            Some(r) => format!("{}!{r}", a1_sheet(sheet)),
            None => a1_sheet(sheet),
        };
        let values = self.inner.sheet_values(agent, &meta.id, &a1).await?;
        let rows = scoped::sheet_rows(values.rows, values.start_row);
        let sel = scoped::select(&rows, true, &scope, max_chars);
        intro.push(format!(
            "Sheet: {sheet} ({} {}: {})",
            titles.len(),
            if titles.len() == 1 { "sheet" } else { "sheets" },
            titles.join(", ")
        ));
        let source = Source {
            intro,
            unit: Unit::Row,
            range,
            max_chars,
        };
        Ok(ToolResult {
            text: scoped::render(&source, &scope, &sel),
        })
    }

    /// Structure without content (gdrive-scoped-reads D6).
    async fn describe_file(
        &self,
        agent: &AgentStore,
        args: DescribeArgs,
    ) -> Result<ToolResult, ToolError> {
        let entry = self.allowed(agent, &args.file_id).await?;
        reject_folder(&entry, "describe_file")?;
        let meta = self.inner.file_metadata(agent, &args.file_id).await?;
        let file = json!({
            "id": meta.id,
            "name": meta.name,
            "mime_type": meta.mime_type,
            "modified_time": meta.modified_time,
        });
        let cap = self.inner.settings.max_file_bytes;
        let size = meta.size.as_deref().and_then(|s| s.parse::<u64>().ok());
        if meta.mime_type == GOOGLE_SHEET {
            let titles = self.inner.sheet_titles(agent, &meta.id).await?;
            let ranges: Vec<String> = titles.iter().map(|t| a1_sheet(t)).collect();
            let values = self
                .inner
                .sheet_values_batch(agent, &meta.id, &ranges)
                .await?;
            let Some(values) = values else {
                let sheets: Vec<Value> = titles.iter().map(|t| json!({ "title": t })).collect();
                return Ok(render(&json!({
                    "file": file,
                    "kind": "google_sheet",
                    "sheets": sheets,
                    "note": format!(
                        "the spreadsheet's values are larger than the {cap}-byte limit, so row \
                         and column counts are not available; read_file with sheet and \
                         range/offset/match, or use download_file and a script"
                    ),
                })));
            };
            let sheets: Vec<Value> = titles
                .iter()
                .enumerate()
                .map(|(i, title)| {
                    let v = values.get(i);
                    let rows = v.map_or(0, |v| {
                        if v.rows.is_empty() {
                            0
                        } else {
                            v.start_row - 1 + v.rows.len()
                        }
                    });
                    let columns = v.map_or(0, |v| v.rows.iter().map(Vec::len).max().unwrap_or(0));
                    let first_row = v
                        .filter(|v| v.start_row == 1)
                        .and_then(|v| v.rows.first().cloned())
                        .unwrap_or_default();
                    json!({
                        "title": title,
                        "rows": rows,
                        "columns": columns,
                        "first_row": first_row,
                    })
                })
                .collect();
            return Ok(render(&json!({
                "file": file,
                "kind": "google_sheet",
                "sheets": sheets,
            })));
        }
        let binary = |note: String| {
            render(&json!({
                "file": file,
                "kind": "binary",
                "size_bytes": size,
                "note": note,
            }))
        };
        let download_hint = "use download_file to save it in the workspace and process it there \
                             (e.g. with Python)";
        let readable = export_mime(&meta.mime_type).is_some()
            || (!is_google_apps(&meta.mime_type) && !known_binary(&meta.mime_type));
        if !readable {
            return Ok(binary(format!(
                "binary file ({}); it cannot be read as text: {download_hint}",
                meta.mime_type
            )));
        }
        if !is_google_apps(&meta.mime_type) && size.is_some_and(|n| n > cap as u64) {
            return Ok(binary(format!(
                "larger than the {cap}-byte read limit: {download_hint}"
            )));
        }
        let Some(text) = self.inner.text_content(agent, &meta).await? else {
            return Ok(binary(format!(
                "binary content ({}); it cannot be read as text: {download_hint}",
                meta.mime_type
            )));
        };
        Ok(render(&json!({
            "file": file,
            "kind": "text",
            "lines": scoped::text_rows(&text).len(),
            "chars": text.chars().count(),
        })))
    }

    async fn create_file(
        &self,
        spec: &AgentSpec,
        agent: &AgentStore,
        args: CreateArgs,
    ) -> Result<ToolResult, ToolError> {
        let name = args.name.trim();
        if name.is_empty() || name.len() > MAX_NAME_LEN {
            return Err(ToolError::InvalidArguments(format!(
                "`name` must be 1-{MAX_NAME_LEN} bytes"
            )));
        }
        self.check_size(&args.content)?;
        let mime = args.mime_type.as_deref().unwrap_or(DEFAULT_MIME);
        let segments = folder_segments(args.folder_path.as_deref().unwrap_or(""))?;
        let folder = self
            .allowed_folder(agent, args.folder_id.as_deref())
            .await?;
        let (folder, created_folders) = self.walk_folders(agent, folder, &segments).await?;
        let created = self
            .inner
            .create_file(
                agent,
                name,
                mime,
                &args.content,
                folder.as_ref().map(|(id, _)| id.as_str()),
            )
            .await?;
        agent
            .add_drive_file(
                &created.id,
                &created.name,
                &created.mime_type,
                DriveFileSource::Created,
            )
            .await
            .map_err(store_error)?;
        let sharing = self.apply_default_sharing(spec, agent, &created.id).await;
        let folder = folder.map(|(id, name)| json!({ "id": id, "name": name }));
        Ok(render(&json!({
            "created": file_json(&created, sharing),
            "folder": folder,
            "created_folders": created_folders,
        })))
    }

    /// The allow-list folder `folder_id` as `(id, name)`; checked before any
    /// request reaches Google.
    async fn allowed_folder(
        &self,
        agent: &AgentStore,
        folder_id: Option<&str>,
    ) -> Result<Option<(String, String)>, ToolError> {
        let Some(id) = folder_id else {
            return Ok(None);
        };
        let entry = self.allowed(agent, id).await?;
        if !is_folder(&entry.mime_type) {
            return Err(ToolError::InvalidArguments(format!(
                "`folder_id` `{id}` is not a folder"
            )));
        }
        Ok(Some((entry.file_id, entry.name)))
    }

    /// Walk `segments` below `folder` (or below the root), reusing allowed
    /// folders and creating the missing ones (drive-folder-placement D4).
    /// Returns the innermost folder and the folders created on the way.
    ///
    /// Each segment's lookup and create run under a per-folder lock, so
    /// concurrent calls of one turn naming the same folder reuse it instead
    /// of each creating a duplicate.
    async fn walk_folders(
        &self,
        agent: &AgentStore,
        mut folder: Option<(String, String)>,
        segments: &[String],
    ) -> Result<(Option<(String, String)>, Vec<Value>), ToolError> {
        let mut created_folders = Vec::new();
        for seg in segments {
            let parent = folder.as_ref().map(|(id, _)| id.as_str());
            let _guard = self
                .inner
                .folder_locks
                .lock(
                    agent.tenant_id().to_string(),
                    agent.key().to_string(),
                    parent,
                    seg,
                )
                .await;
            let mut reuse = None;
            for c in self.inner.find_child_folders(agent, parent, seg).await? {
                let allowed = agent.drive_file(&c.id).await.map_err(store_error)?;
                if allowed.is_some_and(|e| is_folder(&e.mime_type)) {
                    reuse = Some(c);
                    break;
                }
            }
            let next = match reuse {
                Some(f) => f,
                None => {
                    let f = self.inner.create_folder(agent, seg, parent).await?;
                    agent
                        .add_drive_file(&f.id, &f.name, &f.mime_type, DriveFileSource::Created)
                        .await
                        .map_err(store_error)?;
                    created_folders.push(json!({ "id": f.id, "name": f.name }));
                    f
                }
            };
            folder = Some((next.id, next.name));
        }
        Ok((folder, created_folders))
    }

    async fn update_file(
        &self,
        agent: &AgentStore,
        args: UpdateArgs,
    ) -> Result<ToolResult, ToolError> {
        let entry = self.allowed(agent, &args.file_id).await?;
        reject_folder(&entry, "update_file")?;
        if !is_textual(&entry.mime_type) {
            return Err(ToolError::InvalidArguments(format!(
                "`{}` is a binary file ({}); update_file only writes text and would corrupt it. \
                 Use download_file to get it into the workspace, edit it there (e.g. with \
                 Python), then upload_file with file_id `{}` to replace it",
                entry.file_id, entry.mime_type, entry.file_id
            )));
        }
        self.check_size(&args.content)?;
        let target = if entry.mime_type.is_empty() {
            DEFAULT_MIME
        } else {
            &entry.mime_type
        };
        let media = upload_media_type(target)?;
        let updated = self
            .inner
            .update_file(agent, &args.file_id, media, args.content.as_bytes())
            .await?;
        // Refresh the stored name/type; the original source is kept.
        agent
            .add_drive_file(
                &args.file_id,
                &updated.name,
                &updated.mime_type,
                entry.source,
            )
            .await
            .map_err(store_error)?;
        // Replacing content keeps the file's sharing (gdrive-share-link D2).
        let sharing = LinkSharing::recorded(entry.link_shared);
        Ok(render(&json!({ "updated": file_json(&updated, sharing) })))
    }

    /// `edit_file`: read the text, apply the edits platform-side and write
    /// the result back once, unless the file changed since it was read
    /// (gdrive-rename-and-partial-edit D2-D4, D6).
    async fn edit_file(
        &self,
        agent: &AgentStore,
        file_id: &str,
        edits: &[Edit],
    ) -> Result<ToolResult, ToolError> {
        let entry = self.allowed(agent, file_id).await?;
        reject_folder(&entry, "edit_file")?;
        if entry.mime_type == GOOGLE_SHEET {
            return Err(ToolError::InvalidArguments(format!(
                "`{file_id}` is a Google Sheet; edit_file only edits text files and Google \
                 Docs. Use update_file with the sheet's full CSV content instead"
            )));
        }
        let editable = entry.mime_type == GOOGLE_DOC
            || (!is_google_apps(&entry.mime_type) && is_textual(&entry.mime_type));
        if !editable {
            return Err(ToolError::InvalidArguments(format!(
                "`{id}` is not a text file or Google Doc ({kind}); edit_file would corrupt it. \
                 Use download_file to get it into the workspace, edit it there (e.g. with \
                 Python), then upload_file with file_id `{id}` to replace it",
                id = entry.file_id,
                kind = kind_label(&entry.mime_type),
            )));
        }
        let before = self.inner.file_metadata(agent, file_id).await?;
        let text = self.inner.file_text(agent, &before).await?;
        let (content, counts) = edit::apply_edits(&text, edits)
            .map_err(|e| ToolError::InvalidArguments(e.message()))?;
        self.check_size(&content)?;
        let now = self.inner.file_metadata(agent, file_id).await?;
        if now.modified_time != before.modified_time {
            return Err(ToolError::Other(format!(
                "`{file_id}` was modified after it was read (someone may be editing it); no \
                 edit was applied. Read it again with read_file, then retry the edit"
            )));
        }
        let target = if before.mime_type.is_empty() {
            DEFAULT_MIME
        } else {
            &before.mime_type
        };
        let media = upload_media_type(target)?;
        let updated = self
            .inner
            .update_file(agent, file_id, media, content.as_bytes())
            .await?;
        agent
            .add_drive_file(file_id, &updated.name, &updated.mime_type, entry.source)
            .await
            .map_err(store_error)?;
        // Editing content keeps the file's sharing (gdrive-share-link D2).
        let sharing = LinkSharing::recorded(entry.link_shared);
        Ok(render(&json!({
            "edited": file_json(&updated, sharing),
            "replacements": counts,
        })))
    }

    /// `rename_file`: a metadata-only rename of an accessible file or
    /// folder; the allow-list keeps its source and sharing (D5, D6).
    async fn rename_file(
        &self,
        agent: &AgentStore,
        args: RenameArgs,
    ) -> Result<ToolResult, ToolError> {
        let name = rename_target(&args.name)?;
        let entry = self.allowed(agent, &args.file_id).await?;
        let renamed = self.inner.rename_file(agent, &args.file_id, name).await?;
        agent
            .add_drive_file(
                &args.file_id,
                &renamed.name,
                &renamed.mime_type,
                entry.source,
            )
            .await
            .map_err(store_error)?;
        let sharing = LinkSharing::recorded(entry.link_shared);
        Ok(render(&json!({ "renamed": file_json(&renamed, sharing) })))
    }
}

/// The new name for `rename_file`: trimmed, 1-255 characters.
fn rename_target(name: &str) -> Result<&str, ToolError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(ToolError::InvalidArguments(
            "`name` must not be empty".into(),
        ));
    }
    if name.chars().count() > MAX_NAME_LEN {
        return Err(ToolError::InvalidArguments(format!(
            "`name` must be at most {MAX_NAME_LEN} characters"
        )));
    }
    Ok(name)
}

impl GdriveConnector {
    /// Connector id used in agent configuration.
    pub fn id(&self) -> &'static str {
        CONNECTOR_ID
    }

    pub fn tools(&self) -> Vec<ToolDef> {
        vec![
            ToolDef {
                name: "list_files".into(),
                description: "List the Google Drive files and folders this agent may access \
                              (picked by a user or created by the agent). `kind` tells files \
                              from folders. A picked folder only lets you save new files into \
                              it; the files already in it are not accessible unless picked too. \
                              `sharing` is the link sharing this platform set: \
                              anyone_with_link (anyone with the link can view) or private; \
                              sharing an owner changed directly in Google Drive is not shown."
                    .into(),
                input_schema: json!({ "type": "object", "properties": {} }),
            },
            ToolDef {
                name: "describe_file".into(),
                description: "Show the structure of an accessible Google Drive file without its \
                              content: name, type and last modified time; for a Google Sheet \
                              every sheet's name, its row and column count (cells with data) \
                              and its first (header) row; for Google Docs and text files the \
                              line and character count; for binary files the size. Call it \
                              before read_file on a file you do not know yet, to choose the \
                              sheet, range and match keywords. The structure of files used \
                              often can be noted in an agent skill so it need not be looked \
                              up again."
                    .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": { "file_id": { "type": "string" } },
                    "required": ["file_id"],
                }),
            },
            ToolDef {
                name: "read_file".into(),
                description: format!(
                    "Read an accessible Google Drive file as numbered rows or lines. Google \
                     Sheets give one CSV line per sheet row (values as displayed, numbered \
                     with the sheet's row numbers); Google Docs and Slides are exported as \
                     plain text and, like other text files, numbered by line. Every result \
                     starts with a summary: total rows/lines, how many were returned, and \
                     when the {max_chars}-character limit cut it, where the next part \
                     starts. Read only what you need: call describe_file first on an unknown \
                     file, then use `match` (keywords, e.g. a customer or order number), \
                     `offset`/`limit`, or for Sheets `sheet` and `range`; a Sheet's header \
                     row is always included. To find specific items, locate first, then \
                     read: use `match`, or read only the one or two columns that identify \
                     the items (e.g. range B:B), to get their row numbers; the two combine \
                     (`match` with range B:B returns only that column of the matching rows). \
                     Then read just those rows with `offset`/`limit` (without `range`). For totals, reconciliation or anything that \
                     needs every row, do not page through the file: use download_file and \
                     compute with a script in the workspace. The structure of files used \
                     often can be noted in an agent skill. Binary files (xlsx, docx, pdf, \
                     ...) cannot be read this way: use download_file.",
                    max_chars = self.inner.settings.max_read_chars
                ),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "file_id": { "type": "string" },
                        "sheet": {
                            "type": "string",
                            "description": "Google Sheets only: sheet (tab) name; the first \
                                            sheet by default."
                        },
                        "range": {
                            "type": "string",
                            "description": "Google Sheets only: A1 range inside the sheet, \
                                            e.g. A1:F200 or B:D, without a sheet name (use \
                                            `sheet`). Not combinable with offset/limit."
                        },
                        "offset": {
                            "type": "integer",
                            "minimum": 1,
                            "description": "First row (Sheets: sheet row number) or line to \
                                            read; default 1. Use the summary's next start to \
                                            continue a truncated read."
                        },
                        "limit": {
                            "type": "integer",
                            "minimum": 1,
                            "description": "Most rows or lines to read from offset; the \
                                            character limit still applies."
                        },
                        "match": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Keywords: only rows/lines containing any of them \
                                            (case-insensitive substring, whole row) are \
                                            returned, within sheet/range/offset/limit."
                        },
                    },
                    "required": ["file_id"],
                }),
            },
            ToolDef {
                name: "create_file".into(),
                description: "Create a new file in the user's Google Drive; it becomes accessible \
                              to this agent. Use mime_type application/vnd.google-apps.document \
                              (from text) or application/vnd.google-apps.spreadsheet (from CSV) \
                              to create a Google Doc or Sheet. Defaults to text/plain. Where \
                              it goes: folder_id (an accessible folder from list_files with \
                              kind=folder) and/or folder_path (sub-folders like \
                              \"2026-11/reports\", found or created below folder_id, or below \
                              the Drive root without folder_id). With neither, the file goes \
                              to the root of the user's Drive. To save into one of the user's \
                              existing folders, a workspace member must first pick that folder \
                              on the agent's Google services page in the web console. New files \
                              are shared as \"anyone with the link can view\" by default \
                              (members can turn this off on that page); folders never are. The \
                              result has the file's Drive `link` and `sharing` \
                              (anyone_with_link or private); when private, `sharing_note` says \
                              who can open the link and why, so tell the user."
                    .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "name": { "type": "string" },
                        "content": { "type": "string" },
                        "mime_type": { "type": "string" },
                        "folder_id": {
                            "type": "string",
                            "description": "Id of an accessible folder (list_files, kind=folder)."
                        },
                        "folder_path": {
                            "type": "string",
                            "description": "Sub-folders separated by '/', at most 5, created when missing."
                        },
                    },
                    "required": ["name", "content"],
                }),
            },
            ToolDef {
                name: "update_file".into(),
                description: "Replace the WHOLE content of an accessible Google Drive text \
                              file, Google Doc (from text) or Google Sheet (from CSV) with \
                              text. To change, add or remove a few lines of a text file or \
                              Google Doc, use edit_file instead: it sends only the changed \
                              text. A Google Doc is written back as plain text (formatting \
                              such as bold or heading styles is not kept). Binary files \
                              (xlsx, docx, pdf, images, ...) are refused: use download_file, \
                              edit the file in the workspace, then upload_file with file_id."
                    .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "file_id": { "type": "string" },
                        "content": { "type": "string" },
                    },
                    "required": ["file_id", "content"],
                }),
            },
            ToolDef {
                name: "edit_file".into(),
                description: "Change part of an accessible Google Drive text file or Google \
                              Doc without resending the whole file: each edit replaces \
                              `old_text` with `new_text`. `old_text` must be copied exactly \
                              from the file (read it first with read_file, using `match` to \
                              find the line) and must occur exactly once, unless \
                              `replace_all` is set. To add a line, use a neighbouring line as \
                              `old_text` and that line plus the new one as `new_text`; to \
                              delete, use an empty `new_text`. Edits apply in order and the \
                              file is written once, only if every edit succeeds; otherwise \
                              nothing changes. The result gives how many replacements each \
                              edit made, not the content. A Google Doc is written back as \
                              plain text (formatting is not kept). Google Sheets: use \
                              update_file; binary files: download_file, edit, upload_file."
                    .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "file_id": { "type": "string" },
                        "edits": {
                            "type": "array",
                            "minItems": 1,
                            "maxItems": MAX_EDITS,
                            "items": {
                                "type": "object",
                                "properties": {
                                    "old_text": {
                                        "type": "string",
                                        "description": "Exact text to replace, from the file."
                                    },
                                    "new_text": {
                                        "type": "string",
                                        "description": "Replacement; empty to delete."
                                    },
                                    "replace_all": {
                                        "type": "boolean",
                                        "description": "Replace every occurrence instead of requiring exactly one."
                                    },
                                },
                                "required": ["old_text", "new_text"],
                            },
                        },
                    },
                    "required": ["file_id", "edits"],
                }),
            },
            ToolDef {
                name: "rename_file".into(),
                description: "Rename an accessible Google Drive file or folder. Only the name \
                              changes: content, folder and sharing stay as they are. The \
                              result has the file's new name, `link` and `sharing`."
                    .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "file_id": { "type": "string" },
                        "name": {
                            "type": "string",
                            "description": "New name, 1-255 characters."
                        },
                    },
                    "required": ["file_id", "name"],
                }),
            },
            ToolDef {
                name: "download_file".into(),
                description: "Save an accessible Google Drive file into your workspace, byte \
                              for byte, and return its path. Google Docs, Sheets and Slides \
                              are exported as docx, xlsx and pptx. Use this (not read_file) to \
                              work with Excel/Word/PowerPoint/PDF files or to keep formatting \
                              such as cell colours: download, edit with Python in the sandbox \
                              (openpyxl, python-docx and unzip are installed, and \
                              matplotlib with Chinese fonts set up for charts; for a \
                              workbook load it, change values, save \
                              under a new name to keep the template), then upload_file. \
                              Default path: /workspace/drive/<file_id>/<file name>; an \
                              existing file there is replaced."
                    .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "file_id": { "type": "string" },
                        "path": {
                            "type": "string",
                            "description": "Absolute path under /workspace to save to \
                                            (parent folders are created)."
                        },
                    },
                    "required": ["file_id"],
                }),
            },
            ToolDef {
                name: "upload_file".into(),
                description: "Upload a file from your workspace to the user's Google Drive \
                              unchanged (e.g. an .xlsx you produced keeps its formatting and \
                              stays an .xlsx); it becomes accessible to this agent. Where it \
                              goes works like create_file: folder_id and/or folder_path, \
                              otherwise the root of the user's Drive. convert_to_google turns \
                              xlsx/csv into a Google Sheet, docx/txt into a Google Doc, pptx \
                              into Google Slides (some Excel formatting may change). With \
                              file_id, the content of that accessible non-Google file is \
                              replaced instead and the file keeps its id and its sharing. A new \
                              file is shared like create_file's (\"anyone with the link can \
                              view\" by default); the result has its `link` and `sharing`."
                    .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Absolute path under /workspace of the file to upload."
                        },
                        "name": {
                            "type": "string",
                            "description": "File name in Drive; defaults to the workspace file's name."
                        },
                        "mime_type": {
                            "type": "string",
                            "description": "Type of the workspace file; guessed from its extension when omitted."
                        },
                        "folder_id": {
                            "type": "string",
                            "description": "Id of an accessible folder (list_files, kind=folder)."
                        },
                        "folder_path": {
                            "type": "string",
                            "description": "Sub-folders separated by '/', at most 5, created when missing."
                        },
                        "convert_to_google": { "type": "boolean" },
                        "file_id": {
                            "type": "string",
                            "description": "Replace the content of this accessible file instead of creating a new one."
                        },
                    },
                    "required": ["path"],
                }),
            },
        ]
    }

    /// Runs `tool` for `agent`. The agent is resolved through its tenant, so
    /// credentials and files of an agent of another tenant (even with the
    /// same slug) are never reachable.
    pub async fn call_tool(
        &self,
        agent: &AgentSpec,
        tool: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        // Parse arguments first so a typo never reaches Google either.
        enum Call {
            List,
            Describe(DescribeArgs),
            Read(ReadArgs, Scope),
            Create(CreateArgs),
            Update(UpdateArgs),
            Edit(String, Vec<Edit>),
            Rename(RenameArgs),
        }
        let call = match tool {
            "list_files" => Call::List,
            "describe_file" => Call::Describe(parse(args)?),
            "read_file" => {
                let args: ReadArgs = parse(args)?;
                let scope = args.scope()?;
                Call::Read(args, scope)
            }
            "create_file" => Call::Create(parse(args)?),
            "update_file" => Call::Update(parse(args)?),
            "edit_file" => {
                let args: EditArgs = parse(args)?;
                let edits = args.edits()?;
                Call::Edit(args.file_id, edits)
            }
            "rename_file" => {
                let args: RenameArgs = parse(args)?;
                rename_target(&args.name)?;
                Call::Rename(args)
            }
            other => return Err(ToolError::UnknownTool(other.into())),
        };
        let spec = agent;
        // Not enabled or never authorized: the member has to connect.
        let agent = &self
            .ensure_connected(spec)
            .await
            .map_err(|e| with_console_hint(spec, e, GoogleSetting::ConnectDrive))?;
        let result = match call {
            Call::List => self.list_files(agent).await,
            Call::Describe(a) => self.describe_file(agent, a).await,
            Call::Read(a, scope) => self.read_file(agent, a, scope).await,
            Call::Create(a) => self.create_file(spec, agent, a).await,
            Call::Update(a) => self.update_file(agent, a).await,
            Call::Edit(id, edits) => self.edit_file(agent, &id, &edits).await,
            Call::Rename(a) => self.rename_file(agent, a).await,
        };
        // Past the local checks, a NotAuthorized comes from Google: the
        // stored authorization was revoked or expired.
        result.map_err(|e| with_console_hint(spec, e, GoogleSetting::ReconnectDrive))
    }

    /// `download_file`, Google side: fetch an accessible file (Google files
    /// exported to Office formats, D4) and pick where it is saved. The
    /// caller writes it into the workspace; `args.path` was already checked
    /// lexically.
    pub(crate) async fn download(
        &self,
        spec: &AgentSpec,
        args: DownloadArgs,
    ) -> Result<Download, ToolError> {
        let agent = &self
            .ensure_connected(spec)
            .await
            .map_err(|e| with_console_hint(spec, e, GoogleSetting::ConnectDrive))?;
        let result = async {
            let entry = self.allowed(agent, &args.file_id).await?;
            reject_folder(&entry, "download_file")?;
            let meta = self.inner.file_metadata(agent, &args.file_id).await?;
            let export = office_export(&meta.mime_type);
            let bytes = self.inner.file_bytes(agent, &meta).await?;
            let path = args.path.clone().unwrap_or_else(|| {
                format!(
                    "{DOWNLOAD_DIR}/{}/{}",
                    download_name(&meta.id, None),
                    download_name(&meta.name, export.map(|(_, ext)| ext))
                )
            });
            Ok(Download {
                bytes,
                path,
                meta,
                exported_as: export.map(|(mime, _)| mime),
            })
        }
        .await;
        result.map_err(|e| with_console_hint(spec, e, GoogleSetting::ReconnectDrive))
    }

    /// `upload_file`, local checks only (no Google request, workspace not
    /// read yet): the connection, the replaced file or target folder in the
    /// allow-list, the name, type and conversion. `args.path` was already
    /// checked lexically.
    pub(crate) async fn prepare_upload(
        &self,
        spec: &AgentSpec,
        args: UploadArgs,
    ) -> Result<UploadPlan, ToolError> {
        let store = self
            .ensure_connected(spec)
            .await
            .map_err(|e| with_console_hint(spec, e, GoogleSetting::ConnectDrive))?;
        let plan = self.plan_upload(spec, store, args).await;
        plan.map_err(|e| with_console_hint(spec, e, GoogleSetting::ReconnectDrive))
    }

    async fn plan_upload(
        &self,
        spec: &AgentSpec,
        store: AgentStore,
        args: UploadArgs,
    ) -> Result<UploadPlan, ToolError> {
        let base = args.path.rsplit('/').next().unwrap_or_default();
        let media = match args.mime_type.as_deref().map(str::trim) {
            Some(m) if !m.is_empty() => {
                if is_google_apps(m) {
                    return Err(ToolError::InvalidArguments(
                        "`mime_type` is the type of the workspace file; use convert_to_google \
                         to store it as a Google file"
                            .into(),
                    ));
                }
                m.to_owned()
            }
            _ => mime_for_name(base).to_owned(),
        };
        let target = if args.convert_to_google {
            google_target(&media)
                .ok_or_else(|| {
                    ToolError::InvalidArguments(format!(
                        "files of type {media} cannot be converted to a Google file; \
                         convert_to_google supports xlsx/xls/csv (Sheets), docx/doc/txt/md/html \
                         (Docs) and pptx/ppt (Slides)"
                    ))
                })?
                .to_owned()
        } else {
            media.clone()
        };
        if let Some(file_id) = args.file_id.as_deref() {
            if args.folder_id.is_some()
                || args.folder_path.is_some()
                || args.name.is_some()
                || args.convert_to_google
            {
                return Err(ToolError::InvalidArguments(
                    "with `file_id` the file's content is replaced in place; `name`, \
                     `folder_id`, `folder_path` and `convert_to_google` cannot be used"
                        .into(),
                ));
            }
            let entry = self.allowed(&store, file_id).await?;
            reject_folder(&entry, "upload_file with file_id")?;
            if is_google_apps(&entry.mime_type) {
                return Err(ToolError::InvalidArguments(format!(
                    "`{file_id}` is a Google file ({}); its content cannot be replaced by an \
                     upload. Upload a new file instead (optionally with convert_to_google)",
                    entry.mime_type
                )));
            }
            return Ok(UploadPlan {
                spec: spec.clone(),
                name: entry.name.clone(),
                store,
                media,
                target,
                replace: Some(entry),
                folder: None,
                segments: Vec::new(),
            });
        }
        let name = args.name.as_deref().unwrap_or(base).trim().to_owned();
        if name.is_empty() || name.len() > MAX_NAME_LEN {
            return Err(ToolError::InvalidArguments(format!(
                "`name` must be 1-{MAX_NAME_LEN} bytes"
            )));
        }
        let segments = folder_segments(args.folder_path.as_deref().unwrap_or(""))?;
        let folder = self
            .allowed_folder(&store, args.folder_id.as_deref())
            .await?;
        Ok(UploadPlan {
            spec: spec.clone(),
            store,
            name,
            media,
            target,
            replace: None,
            folder,
            segments,
        })
    }

    /// Create path shared by `upload_file` and [`GdriveConnector::upload_prepared`]:
    /// walk (creating) the sub-folders, create the file and add it to the
    /// allow-list as created by the agent, then apply the agent's default
    /// link sharing to the file (gdrive-share-link D2; never to the
    /// folders). Returns the file, its folder, the folders created on the
    /// way and the file's sharing.
    pub(crate) async fn create_new(
        &self,
        plan: UploadPlan,
        bytes: &[u8],
    ) -> Result<NewFile, ToolError> {
        let agent = &plan.store;
        let (folder, created_folders) = self
            .walk_folders(agent, plan.folder, &plan.segments)
            .await?;
        let created = self
            .inner
            .create_file_bytes(
                agent,
                &plan.name,
                &plan.target,
                &plan.media,
                bytes,
                folder.as_ref().map(|(id, _)| id.as_str()),
            )
            .await?;
        agent
            .add_drive_file(
                &created.id,
                &created.name,
                &created.mime_type,
                DriveFileSource::Created,
            )
            .await
            .map_err(store_error)?;
        let sharing = self
            .apply_default_sharing(&plan.spec, agent, &created.id)
            .await;
        Ok(NewFile {
            file: created,
            folder,
            created_folders,
            sharing,
        })
    }

    /// Local checks for creating a new file (no Google request); the same
    /// path as `upload_file` without `file_id`/`convert_to_google`.
    pub(crate) async fn prepare_new_file(
        &self,
        spec: &AgentSpec,
        name: &str,
        mime_type: &str,
        folder_id: Option<String>,
        folder_path: Option<String>,
    ) -> Result<UploadPlan, ToolError> {
        self.prepare_upload(
            spec,
            UploadArgs {
                path: name.to_owned(),
                name: Some(name.to_owned()),
                mime_type: Some(mime_type.to_owned()),
                folder_id,
                folder_path,
                convert_to_google: false,
                file_id: None,
            },
        )
        .await
    }

    /// `upload_file`, Google side for a prepared new file (size cap,
    /// console hints) returning the created file, its folder and sharing.
    pub(crate) async fn finish_new_file(
        &self,
        plan: UploadPlan,
        bytes: Vec<u8>,
    ) -> Result<NewFile, ToolError> {
        let spec = plan.spec.clone();
        let cap = self.inner.settings.max_file_bytes;
        let result = if bytes.len() > cap {
            Err(ToolError::InvalidArguments(format!(
                "the file is larger than the {cap}-byte limit"
            )))
        } else {
            self.create_new(plan, &bytes).await
        };
        result.map_err(|e| with_console_hint(&spec, e, GoogleSetting::ReconnectDrive))
    }

    /// `upload_file`, Google side: create (or replace) the file from the
    /// workspace file's `bytes`.
    pub(crate) async fn finish_upload(
        &self,
        plan: UploadPlan,
        bytes: Vec<u8>,
    ) -> Result<ToolResult, ToolError> {
        let spec = plan.spec.clone();
        let result = self.upload(plan, bytes).await;
        result.map_err(|e| with_console_hint(&spec, e, GoogleSetting::ReconnectDrive))
    }

    async fn upload(&self, plan: UploadPlan, bytes: Vec<u8>) -> Result<ToolResult, ToolError> {
        let cap = self.inner.settings.max_file_bytes;
        if bytes.len() > cap {
            return Err(ToolError::InvalidArguments(format!(
                "the file is larger than the {cap}-byte limit"
            )));
        }
        let agent = &plan.store;
        if let Some(entry) = plan.replace {
            let updated = self
                .inner
                .update_file(agent, &entry.file_id, &plan.media, &bytes)
                .await?;
            agent
                .add_drive_file(
                    &entry.file_id,
                    &updated.name,
                    &updated.mime_type,
                    entry.source,
                )
                .await
                .map_err(store_error)?;
            // Replacing content keeps the file's sharing (gdrive-share-link D2).
            let sharing = LinkSharing::recorded(entry.link_shared);
            return Ok(render(&json!({
                "updated": file_json(&updated, sharing),
                "bytes": bytes.len(),
            })));
        }
        let NewFile {
            file: created,
            folder,
            created_folders,
            sharing,
        } = self.create_new(plan, &bytes).await?;
        let folder = folder.map(|(id, name)| json!({ "id": id, "name": name }));
        Ok(render(&json!({
            "created": file_json(&created, sharing),
            "bytes": bytes.len(),
            "folder": folder,
            "created_folders": created_folders,
        })))
    }
}

/// Appends how to fix an authorization error in the console
/// (connectors-to-console D7): `setting` for a missing or broken
/// authorization, "add files" for a file outside the allow-list.
fn with_console_hint(agent: &AgentSpec, e: ToolError, setting: GoogleSetting) -> ToolError {
    let name = if agent.name.trim().is_empty() {
        agent.id.as_str()
    } else {
        agent.name.as_str()
    };
    match e {
        ToolError::NotAuthorized(m) => {
            ToolError::NotAuthorized(format!("{m}; {}", console_setting_hint(name, setting)))
        }
        ToolError::ResourceNotAuthorized(m) => ToolError::ResourceNotAuthorized(format!(
            "{m}; to give access, {}",
            console_setting_hint(name, GoogleSetting::AddDriveFiles)
        )),
        other => other,
    }
}
