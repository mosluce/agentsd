//! Drive API v3 calls made with an agent's access token.
//!
//! Callers must check the agent's allow-list before calling anything here.

use agents_core::connector::ToolError;
use agents_store::{AgentStore, SecretString};
use reqwest::{RequestBuilder, Response, StatusCode};
use serde::Deserialize;
use url::Url;

use crate::Inner;
use crate::edit::normalize;
use crate::sharing::SharingFailure;
use crate::tokens::TokenError;
use agents_google_oauth::transport;

const FILE_FIELDS: &str = "id,name,mimeType,size,modifiedTime";

pub(crate) const GOOGLE_DOC: &str = "application/vnd.google-apps.document";
pub(crate) const GOOGLE_SHEET: &str = "application/vnd.google-apps.spreadsheet";
pub(crate) const GOOGLE_SLIDES: &str = "application/vnd.google-apps.presentation";
pub(crate) const GOOGLE_FOLDER: &str = "application/vnd.google-apps.folder";
const GOOGLE_APPS_PREFIX: &str = "application/vnd.google-apps.";

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FileMeta {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    /// Absent for Google Docs/Sheets/Slides.
    #[serde(default)]
    pub size: Option<String>,
    /// RFC 3339; absent in older mocks.
    #[serde(default)]
    pub modified_time: Option<String>,
}

impl From<TokenError> for ToolError {
    fn from(e: TokenError) -> Self {
        match e {
            TokenError::NotConnected | TokenError::Reauthorize => {
                ToolError::NotAuthorized(e.to_string())
            }
            TokenError::Other(m) => ToolError::Other(m),
        }
    }
}

/// Export format for Google Workspace types (D8).
pub(crate) fn export_mime(mime: &str) -> Option<&'static str> {
    match mime {
        GOOGLE_DOC | GOOGLE_SLIDES => Some("text/plain"),
        GOOGLE_SHEET => Some("text/csv"),
        _ => None,
    }
}

pub(crate) fn is_google_apps(mime: &str) -> bool {
    mime.starts_with(GOOGLE_APPS_PREFIX)
}

/// Media type to upload so Drive stores (or converts to) `target_mime`.
pub(crate) fn upload_media_type(target_mime: &str) -> Result<&str, ToolError> {
    match target_mime {
        GOOGLE_DOC => Ok("text/plain"),
        GOOGLE_SHEET => Ok("text/csv"),
        m if is_google_apps(m) => Err(ToolError::InvalidArguments(format!(
            "cannot write text content to a file of type {m}"
        ))),
        m => Ok(m),
    }
}

/// A Google Doc's `text/plain` export with one blank line per empty paragraph,
/// no BOM and LF line ends.
///
/// Google exports every empty paragraph as two blank lines, but imports every
/// blank line as an empty paragraph (measured on the real API, 2026-12-25), so
/// writing an export back unchanged doubles them each time
/// (fix-gdoc-blank-line-growth D1). Each run of n blank lines becomes
/// ⌈n / 2⌉; rounding up never removes a run entirely.
pub(crate) fn undouble_blank_lines(export: &str) -> String {
    let text = normalize(export);
    let mut out = String::with_capacity(text.len());
    let mut blank = 0usize;
    for line in text.split_inclusive('\n') {
        if line == "\n" {
            blank += 1;
            // Keep the 1st, 3rd, 5th, ... line of the run.
            if blank.is_multiple_of(2) {
                continue;
            }
        } else {
            blank = 0;
        }
        out.push_str(line);
    }
    out
}

pub(crate) const XLSX: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";
pub(crate) const DOCX: &str =
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
pub(crate) const PPTX: &str =
    "application/vnd.openxmlformats-officedocument.presentationml.presentation";
pub(crate) const OCTET_STREAM: &str = "application/octet-stream";

/// Office format (and file extension) a Google Workspace file is exported
/// to by `download_file` (gdrive-binary-files D4).
pub(crate) fn office_export(mime: &str) -> Option<(&'static str, &'static str)> {
    match mime {
        GOOGLE_DOC => Some((DOCX, "docx")),
        GOOGLE_SHEET => Some((XLSX, "xlsx")),
        GOOGLE_SLIDES => Some((PPTX, "pptx")),
        _ => None,
    }
}

/// Media type of a workspace file, from its extension (D5).
pub(crate) fn mime_for_name(name: &str) -> &'static str {
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "xlsx" => XLSX,
        "xls" => "application/vnd.ms-excel",
        "docx" => DOCX,
        "doc" => "application/msword",
        "pptx" => PPTX,
        "ppt" => "application/vnd.ms-powerpoint",
        "pdf" => "application/pdf",
        "csv" => "text/csv",
        "tsv" => "text/tab-separated-values",
        "txt" | "log" => "text/plain",
        "md" => "text/markdown",
        "html" | "htm" => "text/html",
        "json" => "application/json",
        "xml" => "application/xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "zip" => "application/zip",
        _ => OCTET_STREAM,
    }
}

/// Google type an upload of `source_mime` is converted to when asked (D5).
pub(crate) fn google_target(source_mime: &str) -> Option<&'static str> {
    match source_mime {
        XLSX | "application/vnd.ms-excel" | "text/csv" | "text/tab-separated-values" => {
            Some(GOOGLE_SHEET)
        }
        DOCX | "application/msword" | "text/plain" | "text/markdown" | "text/html" => {
            Some(GOOGLE_DOC)
        }
        PPTX | "application/vnd.ms-powerpoint" => Some(GOOGLE_SLIDES),
        _ => None,
    }
}

/// Whether `update_file` may replace this file's content with text (D6).
pub(crate) fn is_textual(mime: &str) -> bool {
    mime.is_empty()
        || mime == GOOGLE_DOC
        || mime == GOOGLE_SHEET
        || mime.starts_with("text/")
        || matches!(mime, "application/json" | "application/xml")
}

/// Longest file name kept for a download, in bytes.
const MAX_DOWNLOAD_NAME: usize = 200;

/// File name a download is saved under: path separators, NUL and control
/// characters replaced, no leading dot, at most [`MAX_DOWNLOAD_NAME`]
/// bytes, and the export extension added for Google files.
pub(crate) fn download_name(name: &str, export_ext: Option<&str>) -> String {
    let mut out: String = name
        .trim()
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    while out.starts_with('.') {
        out.replace_range(..1, "_");
    }
    let ext = export_ext
        .filter(|e| !out.to_ascii_lowercase().ends_with(&format!(".{e}")))
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    let keep = MAX_DOWNLOAD_NAME.saturating_sub(ext.len());
    if out.len() > keep {
        let mut end = keep;
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
    }
    if out.is_empty() {
        out.push_str("file");
    }
    out + &ext
}

fn file_url(base: &Url, id: &str, export: bool) -> Url {
    let mut url = base.join("files").expect("valid API base");
    {
        let mut segs = url.path_segments_mut().expect("http(s) API base");
        segs.push(id);
        if export {
            segs.push("export");
        }
    }
    url
}

fn too_large(cap: usize) -> ToolError {
    ToolError::Other(format!(
        "file is larger than the {cap}-byte limit of this connector"
    ))
}

impl Inner {
    /// Send a Drive request with `agent`'s access token, refreshing and
    /// retrying once when Google answers 401.
    async fn send(
        &self,
        agent: &AgentStore,
        build: impl Fn() -> RequestBuilder,
    ) -> Result<Response, ToolError> {
        self.send_api(agent, Api::Drive, build).await
    }

    /// [`Self::send`] for any Google API reached with the Drive credential.
    async fn send_api(
        &self,
        agent: &AgentStore,
        api: Api,
        build: impl Fn() -> RequestBuilder,
    ) -> Result<Response, ToolError> {
        let (resp, token) = self.send_raw(agent, build).await?;
        if resp.status().is_success() {
            Ok(resp)
        } else {
            Err(self.api_error(agent, api, resp, &token).await)
        }
    }

    /// Sends with `agent`'s access token, refreshing and retrying once on
    /// 401; any other response is returned as is, with the token used.
    async fn send_raw(
        &self,
        agent: &AgentStore,
        build: impl Fn() -> RequestBuilder,
    ) -> Result<(Response, SecretString), ToolError> {
        let mut retried = false;
        loop {
            let token = self.access_token(agent).await?;
            let resp = build()
                .bearer_auth(token.expose())
                .send()
                .await
                .map_err(|e| ToolError::Other(transport(&e)))?;
            match resp.status() {
                StatusCode::UNAUTHORIZED if !retried => {
                    self.tokens.invalidate(agent).await;
                    retried = true;
                }
                StatusCode::UNAUTHORIZED => {
                    self.tokens.invalidate(agent).await;
                    return Err(TokenError::Reauthorize.into());
                }
                _ => return Ok((resp, token)),
            }
        }
    }

    /// Gives "anyone with the link" read access to file `id`, not
    /// discoverable (gdrive-share-link D1). The caller checked that the
    /// agent created the file and that it is not a folder.
    pub(crate) async fn share_anyone_reader(
        &self,
        agent: &AgentStore,
        id: &str,
    ) -> Result<(), SharingError> {
        let mut url = permissions_url(&self.settings.endpoints.drive_api, id, None);
        url.query_pairs_mut()
            .append_pair("supportsAllDrives", "true")
            .append_pair("fields", "id");
        let body = serde_json::json!({
            "type": "anyone",
            "role": "reader",
            "allowFileDiscovery": false,
        });
        let (resp, token) = self
            .send_raw(agent, || self.http.post(url.clone()).json(&body))
            .await
            .map_err(SharingError::other)?;
        if resp.status().is_success() {
            return Ok(());
        }
        Err(self.sharing_error(agent, resp, &token).await)
    }

    /// Removes the "anyone with the link" permission of file `id` (the
    /// fixed permission id `anyoneWithLink`), leaving every other
    /// permission alone; 404 = already private (gdrive-share-link D1).
    pub(crate) async fn unshare_anyone(
        &self,
        agent: &AgentStore,
        id: &str,
    ) -> Result<(), SharingError> {
        let mut url = permissions_url(
            &self.settings.endpoints.drive_api,
            id,
            Some(ANYONE_WITH_LINK),
        );
        url.query_pairs_mut()
            .append_pair("supportsAllDrives", "true");
        let (resp, token) = self
            .send_raw(agent, || self.http.delete(url.clone()))
            .await
            .map_err(SharingError::other)?;
        if resp.status().is_success() || resp.status() == StatusCode::NOT_FOUND {
            return Ok(());
        }
        Err(self.sharing_error(agent, resp, &token).await)
    }

    /// Classifies a failed permissions response (gdrive-share-link D2) and
    /// keeps a redacted message for logs.
    async fn sharing_error(
        &self,
        agent: &AgentStore,
        resp: Response,
        token: &SecretString,
    ) -> SharingError {
        let status = resp.status();
        let body = resp.json::<ErrorBody>().await.ok();
        let (message, reasons) = match &body {
            Some(b) => (
                b.error.message.clone(),
                b.error
                    .details
                    .iter()
                    .chain(&b.error.errors)
                    .map(|r| r.reason.as_str())
                    .collect::<Vec<_>>(),
            ),
            None => (String::new(), Vec::new()),
        };
        let kind = classify_sharing_failure(status, &reasons, &message);
        let message = self.redact_for(agent, message, token).await;
        let detail = if message.is_empty() {
            format!("{status}")
        } else {
            format!("{status}: {message}")
        };
        SharingError { kind, detail }
    }

    pub(crate) async fn file_metadata(
        &self,
        agent: &AgentStore,
        id: &str,
    ) -> Result<FileMeta, ToolError> {
        let mut url = file_url(&self.settings.endpoints.drive_api, id, false);
        url.query_pairs_mut()
            .append_pair("fields", FILE_FIELDS)
            .append_pair("supportsAllDrives", "true");
        let resp = self.send(agent, || self.http.get(url.clone())).await?;
        resp.json()
            .await
            .map_err(|_| ToolError::Other("malformed Drive metadata response".into()))
    }

    /// File content as text: Google Workspace files are exported, everything
    /// else is downloaded. Larger than `max_file_bytes` → error.
    pub(crate) async fn file_text(
        &self,
        agent: &AgentStore,
        meta: &FileMeta,
    ) -> Result<String, ToolError> {
        if export_mime(&meta.mime_type).is_none() && is_google_apps(&meta.mime_type) {
            return Err(ToolError::Other(format!(
                "files of type {} cannot be read as text",
                meta.mime_type
            )));
        }
        self.text_content(agent, meta).await?.ok_or_else(|| {
            ToolError::Other(format!(
                "file is binary ({}) and cannot be returned as text; use download_file to save \
                 it in the workspace and process it there (e.g. with Python)",
                meta.mime_type
            ))
        })
    }

    /// [`Self::file_text`], with `None` for content that is not UTF-8. The
    /// blank lines of a Google Doc are its empty paragraphs
    /// ([`undouble_blank_lines`]).
    pub(crate) async fn text_content(
        &self,
        agent: &AgentStore,
        meta: &FileMeta,
    ) -> Result<Option<String>, ToolError> {
        let bytes = self
            .download(agent, meta, export_mime(&meta.mime_type))
            .await?;
        let text = String::from_utf8(bytes).ok();
        Ok(if meta.mime_type == GOOGLE_DOC {
            text.map(|t| undouble_blank_lines(&t))
        } else {
            text
        })
    }

    /// File content as bytes for `download_file`: Google Docs, Sheets and
    /// Slides are exported as docx, xlsx and pptx, everything else is
    /// downloaded unchanged. Larger than `max_file_bytes` → error.
    pub(crate) async fn file_bytes(
        &self,
        agent: &AgentStore,
        meta: &FileMeta,
    ) -> Result<Vec<u8>, ToolError> {
        let export = office_export(&meta.mime_type).map(|(mime, _)| mime);
        self.download(agent, meta, export).await
    }

    /// Export `meta` as `export`, or download it unchanged when `None`.
    async fn download(
        &self,
        agent: &AgentStore,
        meta: &FileMeta,
        export: Option<&str>,
    ) -> Result<Vec<u8>, ToolError> {
        let cap = self.settings.max_file_bytes;
        let url = if let Some(export) = export {
            let mut url = file_url(&self.settings.endpoints.drive_api, &meta.id, true);
            url.query_pairs_mut().append_pair("mimeType", export);
            url
        } else if is_google_apps(&meta.mime_type) {
            return Err(ToolError::Other(format!(
                "files of type {} cannot be downloaded",
                meta.mime_type
            )));
        } else {
            if meta
                .size
                .as_deref()
                .and_then(|s| s.parse::<u64>().ok())
                .is_some_and(|n| n > cap as u64)
            {
                return Err(too_large(cap));
            }
            let mut url = file_url(&self.settings.endpoints.drive_api, &meta.id, false);
            url.query_pairs_mut()
                .append_pair("alt", "media")
                .append_pair("supportsAllDrives", "true");
            url
        };
        let resp = self.send(agent, || self.http.get(url.clone())).await?;
        read_capped(resp, cap).await
    }

    /// Create a file with a multipart upload, inside `parent` when given
    /// (the caller has checked the parent is an allowed folder).
    pub(crate) async fn create_file(
        &self,
        agent: &AgentStore,
        name: &str,
        target_mime: &str,
        content: &str,
        parent: Option<&str>,
    ) -> Result<FileMeta, ToolError> {
        let media = upload_media_type(target_mime)?;
        self.create_file_bytes(agent, name, target_mime, media, content.as_bytes(), parent)
            .await
    }

    /// Create a file from `content` of type `media`, stored as `target_mime`
    /// (a Google type converts it), inside `parent` when given.
    pub(crate) async fn create_file_bytes(
        &self,
        agent: &AgentStore,
        name: &str,
        target_mime: &str,
        media: &str,
        content: &[u8],
        parent: Option<&str>,
    ) -> Result<FileMeta, ToolError> {
        let mut metadata = serde_json::json!({ "name": name, "mimeType": target_mime });
        if let Some(parent) = parent {
            metadata["parents"] = serde_json::json!([parent]);
        }
        let (boundary, body) = multipart_related(&metadata.to_string(), media, content);
        let mut url = self
            .settings
            .endpoints
            .upload_api
            .join("files")
            .expect("valid API base");
        url.query_pairs_mut()
            .append_pair("uploadType", "multipart")
            .append_pair("fields", FILE_FIELDS)
            .append_pair("supportsAllDrives", "true");
        let content_type = format!("multipart/related; boundary={boundary}");
        let resp = self
            .send(agent, || {
                self.http
                    .post(url.clone())
                    .header(reqwest::header::CONTENT_TYPE, &content_type)
                    .body(body.clone())
            })
            .await?;
        resp.json()
            .await
            .map_err(|_| ToolError::Other("malformed Drive create response".into()))
    }

    /// Replace a file's content with a media upload.
    pub(crate) async fn update_file(
        &self,
        agent: &AgentStore,
        id: &str,
        media_type: &str,
        content: &[u8],
    ) -> Result<FileMeta, ToolError> {
        let mut url = file_url(&self.settings.endpoints.upload_api, id, false);
        url.query_pairs_mut()
            .append_pair("uploadType", "media")
            .append_pair("fields", FILE_FIELDS)
            .append_pair("supportsAllDrives", "true");
        let resp = self
            .send(agent, || {
                self.http
                    .patch(url.clone())
                    .header(reqwest::header::CONTENT_TYPE, media_type)
                    .body(content.to_vec())
            })
            .await?;
        resp.json()
            .await
            .map_err(|_| ToolError::Other("malformed Drive update response".into()))
    }

    /// Rename file or folder `id`: a metadata-only `PATCH` on the Drive API
    /// (not the upload endpoint), so content, parents and sharing stay as
    /// they are (gdrive-rename-and-partial-edit D5).
    pub(crate) async fn rename_file(
        &self,
        agent: &AgentStore,
        id: &str,
        name: &str,
    ) -> Result<FileMeta, ToolError> {
        let mut url = file_url(&self.settings.endpoints.drive_api, id, false);
        url.query_pairs_mut()
            .append_pair("fields", FILE_FIELDS)
            .append_pair("supportsAllDrives", "true");
        let body = serde_json::json!({ "name": name });
        let resp = self
            .send(agent, || self.http.patch(url.clone()).json(&body))
            .await?;
        resp.json()
            .await
            .map_err(|_| ToolError::Other("malformed Drive rename response".into()))
    }

    /// Folders named exactly `name` directly inside `parent` (`None` = the
    /// root of My Drive), not trashed. Under `drive.file` Google only returns
    /// folders this app can see; callers still filter by the allow-list.
    pub(crate) async fn find_child_folders(
        &self,
        agent: &AgentStore,
        parent: Option<&str>,
        name: &str,
    ) -> Result<Vec<FileMeta>, ToolError> {
        #[derive(Deserialize)]
        struct Listing {
            #[serde(default)]
            files: Vec<FileMeta>,
        }
        let mut url = self
            .settings
            .endpoints
            .drive_api
            .join("files")
            .expect("valid API base");
        url.query_pairs_mut()
            .append_pair("q", &child_folder_query(parent.unwrap_or("root"), name))
            .append_pair("fields", &format!("files({FILE_FIELDS})"))
            .append_pair("pageSize", "100")
            .append_pair("supportsAllDrives", "true")
            .append_pair("includeItemsFromAllDrives", "true");
        let resp = self.send(agent, || self.http.get(url.clone())).await?;
        let listing: Listing = resp
            .json()
            .await
            .map_err(|_| ToolError::Other("malformed Drive list response".into()))?;
        Ok(listing.files)
    }

    /// Create an empty folder named `name` inside `parent` (`None` = root).
    pub(crate) async fn create_folder(
        &self,
        agent: &AgentStore,
        name: &str,
        parent: Option<&str>,
    ) -> Result<FileMeta, ToolError> {
        let mut metadata = serde_json::json!({ "name": name, "mimeType": GOOGLE_FOLDER });
        if let Some(parent) = parent {
            metadata["parents"] = serde_json::json!([parent]);
        }
        let mut url = self
            .settings
            .endpoints
            .drive_api
            .join("files")
            .expect("valid API base");
        url.query_pairs_mut()
            .append_pair("fields", FILE_FIELDS)
            .append_pair("supportsAllDrives", "true");
        let resp = self
            .send(agent, || self.http.post(url.clone()).json(&metadata))
            .await?;
        resp.json()
            .await
            .map_err(|_| ToolError::Other("malformed Drive folder response".into()))
    }
}

/// Error when the platform's Google Cloud project has not enabled the
/// Sheets API (gdrive-scoped-reads D1): never silently falls back to CSV.
pub(crate) const SHEETS_DISABLED: &str = "the platform has not enabled the Google Sheets API \
     yet (SERVICE_DISABLED), so spreadsheets cannot be read or described; a platform admin \
     must enable it in the Google Cloud project. Meanwhile gdrive_download_file still works \
     (the spreadsheet is saved as xlsx)";

/// Which Google API a request goes to (error wording only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Api {
    Drive,
    Sheets,
}

impl Api {
    fn name(self) -> &'static str {
        match self {
            Api::Drive => "Google Drive",
            Api::Sheets => "Google Sheets",
        }
    }
}

/// Values of one spreadsheet range, as formatted in the sheet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SheetValues {
    /// Sheet row number of `rows[0]` (from the response's `range`).
    pub start_row: usize,
    pub rows: Vec<Vec<String>>,
}

#[derive(Deserialize)]
struct ValueRange {
    #[serde(default)]
    range: String,
    #[serde(default)]
    values: Vec<Vec<serde_json::Value>>,
}

impl From<ValueRange> for SheetValues {
    fn from(v: ValueRange) -> Self {
        let rows = v
            .values
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|c| match c {
                        serde_json::Value::String(s) => s,
                        serde_json::Value::Null => String::new(),
                        other => other.to_string(),
                    })
                    .collect()
            })
            .collect();
        Self {
            start_row: start_row(&v.range),
            rows,
        }
    }
}

/// First row number of an A1 range such as `'訂單'!A5:C20` (→ 5); 1 when
/// the range names no row (`Sheet1`, `A:C`).
pub(crate) fn start_row(range: &str) -> usize {
    let cells = match range.rsplit_once('!') {
        Some((_, cells)) => cells,
        None if range.starts_with('\'') => "",
        None => range,
    };
    let first = cells.split(':').next().unwrap_or_default();
    let digits: String = first
        .chars()
        .skip_while(|c| c.is_ascii_alphabetic() || *c == '$')
        .filter(char::is_ascii_digit)
        .collect();
    digits.parse().ok().filter(|n| *n > 0).unwrap_or(1)
}

/// A sheet title as the sheet part of an A1 range: always single-quoted,
/// a `'` in the title doubled.
pub(crate) fn a1_sheet(title: &str) -> String {
    format!("'{}'", title.replace('\'', "''"))
}

fn sheets_url(base: &Url, id: &str, tail: &[&str]) -> Url {
    let mut url = base.join("spreadsheets").expect("valid API base");
    {
        let mut segs = url.path_segments_mut().expect("http(s) API base");
        segs.push(id);
        segs.extend(tail);
    }
    url
}

fn malformed_sheets() -> ToolError {
    ToolError::Other("malformed Google Sheets response".into())
}

impl Inner {
    /// Sheet titles of spreadsheet `id`, in tab order (`spreadsheets.get`).
    pub(crate) async fn sheet_titles(
        &self,
        agent: &AgentStore,
        id: &str,
    ) -> Result<Vec<String>, ToolError> {
        #[derive(Deserialize)]
        struct Spreadsheet {
            #[serde(default)]
            sheets: Vec<Sheet>,
        }
        #[derive(Deserialize)]
        struct Sheet {
            properties: Props,
        }
        #[derive(Deserialize)]
        struct Props {
            #[serde(default)]
            title: String,
            #[serde(default)]
            index: i64,
        }
        let mut url = sheets_url(&self.settings.endpoints.sheets_api, id, &[]);
        url.query_pairs_mut()
            .append_pair("fields", "sheets.properties(title,index)");
        let resp = self
            .send_api(agent, Api::Sheets, || self.http.get(url.clone()))
            .await?;
        let body = read_capped(resp, self.settings.max_file_bytes).await?;
        let mut sheet: Spreadsheet =
            serde_json::from_slice(&body).map_err(|_| malformed_sheets())?;
        sheet.sheets.sort_by_key(|s| s.properties.index);
        Ok(sheet
            .sheets
            .into_iter()
            .map(|s| s.properties.title)
            .collect())
    }

    /// Formatted values of range `a1` (`values.get`, rows major). Larger
    /// than `max_file_bytes` → error.
    pub(crate) async fn sheet_values(
        &self,
        agent: &AgentStore,
        id: &str,
        a1: &str,
    ) -> Result<SheetValues, ToolError> {
        let mut url = sheets_url(&self.settings.endpoints.sheets_api, id, &["values", a1]);
        url.query_pairs_mut()
            .append_pair("valueRenderOption", "FORMATTED_VALUE")
            .append_pair("majorDimension", "ROWS");
        let resp = self
            .send_api(agent, Api::Sheets, || self.http.get(url.clone()))
            .await?;
        let body = read_capped(resp, self.settings.max_file_bytes).await?;
        let range: ValueRange = serde_json::from_slice(&body).map_err(|_| malformed_sheets())?;
        Ok(range.into())
    }

    /// Formatted values of every range in `ranges` (`values.batchGet`), in
    /// order; `None` when the response is larger than `max_file_bytes`.
    pub(crate) async fn sheet_values_batch(
        &self,
        agent: &AgentStore,
        id: &str,
        ranges: &[String],
    ) -> Result<Option<Vec<SheetValues>>, ToolError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Batch {
            #[serde(default)]
            value_ranges: Vec<ValueRange>,
        }
        let mut url = sheets_url(
            &self.settings.endpoints.sheets_api,
            id,
            &["values:batchGet"],
        );
        {
            let mut q = url.query_pairs_mut();
            for r in ranges {
                q.append_pair("ranges", r);
            }
            q.append_pair("valueRenderOption", "FORMATTED_VALUE")
                .append_pair("majorDimension", "ROWS");
        }
        let resp = self
            .send_api(agent, Api::Sheets, || self.http.get(url.clone()))
            .await?;
        let Some(body) = read_capped_opt(resp, self.settings.max_file_bytes).await? else {
            return Ok(None);
        };
        let batch: Batch = serde_json::from_slice(&body).map_err(|_| malformed_sheets())?;
        Ok(Some(
            batch.value_ranges.into_iter().map(Into::into).collect(),
        ))
    }
}

/// A Drive query string literal: `\` and `'` escaped so a name can never end
/// the literal and add query terms.
fn query_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if c == '\\' || c == '\'' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('\'');
    out
}

/// Drive `q` for non-trashed folders named `name` directly inside `parent`.
pub(crate) fn child_folder_query(parent: &str, name: &str) -> String {
    format!(
        "{} in parents and name = {} and mimeType = {} and trashed = false",
        query_literal(parent),
        query_literal(name),
        query_literal(GOOGLE_FOLDER),
    )
}

async fn read_capped(resp: Response, cap: usize) -> Result<Vec<u8>, ToolError> {
    read_capped_opt(resp, cap)
        .await?
        .ok_or_else(|| too_large(cap))
}

/// The response body, or `None` when it is larger than `cap` bytes.
async fn read_capped_opt(mut resp: Response, cap: usize) -> Result<Option<Vec<u8>>, ToolError> {
    if resp.content_length().is_some_and(|n| n > cap as u64) {
        return Ok(None);
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| ToolError::Other(transport(&e)))?
    {
        if buf.len() + chunk.len() > cap {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(Some(buf))
}

impl Inner {
    /// Turn a Google error response into a tool error. Only Google's message
    /// is kept, and every secret this process holds for the call (access
    /// token, the agent's refresh token, the OAuth client secret) is scrubbed
    /// from it defensively.
    async fn api_error(
        &self,
        agent: &AgentStore,
        api: Api,
        resp: Response,
        token: &SecretString,
    ) -> ToolError {
        let status = resp.status();
        let body = resp.json::<ErrorBody>().await.ok();
        let disabled = body.as_ref().is_some_and(|b| {
            b.error
                .details
                .iter()
                .chain(&b.error.errors)
                .any(|r| r.reason == "SERVICE_DISABLED" || r.reason == "accessNotConfigured")
        });
        if api == Api::Sheets && status == StatusCode::FORBIDDEN && disabled {
            tracing::warn!(
                "Google Sheets API is disabled in the platform's Google Cloud project \
                 (SERVICE_DISABLED); spreadsheet reads fail until it is enabled"
            );
            return ToolError::Other(SHEETS_DISABLED.into());
        }
        let message = body.map(|b| b.error.message).unwrap_or_default();
        let message = self.redact_for(agent, message, token).await;
        let what = match (status, api) {
            (StatusCode::NOT_FOUND, Api::Drive) => "file not found or not shared with this app",
            (StatusCode::NOT_FOUND, Api::Sheets) => {
                "spreadsheet not found or not shared with this app"
            }
            (StatusCode::FORBIDDEN, _) => "access denied",
            (StatusCode::TOO_MANY_REQUESTS, _) => "rate limited",
            _ => "request failed",
        };
        let name = api.name();
        if message.is_empty() {
            ToolError::Other(format!("{name} {what} ({status})"))
        } else {
            ToolError::Other(format!("{name} {what} ({status}): {message}"))
        }
    }

    /// Scrubs every secret this process holds for a call (access token,
    /// the agent's refresh token, the OAuth client secret) from a Google
    /// message, defensively.
    async fn redact_for(
        &self,
        agent: &AgentStore,
        message: String,
        token: &SecretString,
    ) -> String {
        if message.is_empty() {
            return message;
        }
        let mut secrets = vec![
            token.expose().to_owned(),
            self.settings.client_secret.expose().to_owned(),
        ];
        if let Ok(Some(credential)) = agent.drive_credential(&self.settings.master_key).await {
            secrets.push(credential.refresh_token.expose().to_owned());
        }
        redact(message, &secrets)
    }
}

/// A Google error response body.
#[derive(Deserialize)]
struct ErrorBody {
    error: ErrorDetail,
}

#[derive(Deserialize)]
struct ErrorDetail {
    #[serde(default)]
    message: String,
    /// `google.rpc.ErrorInfo` and friends (`reason`).
    #[serde(default)]
    details: Vec<ErrorReason>,
    /// Legacy error list (`reason`).
    #[serde(default)]
    errors: Vec<ErrorReason>,
}

#[derive(Deserialize)]
struct ErrorReason {
    #[serde(default)]
    reason: String,
}

/// Permission id Drive reserves for the "anyone with the link" permission.
const ANYONE_WITH_LINK: &str = "anyoneWithLink";

/// 403 `reason`s meaning the organization's sharing policy forbids the
/// share (gdrive-share-link D2; from Google's documentation, to be
/// completed from real error bodies).
const ORG_POLICY_REASONS: [&str; 6] = [
    "publishOutNotPermitted",
    "cannotShareTeamDriveWithNonGoogleAccounts",
    "cannotShareTeamDriveTopFolderWithAnyoneOrDomains",
    "teamDriveDomainUsersOnlyRestriction",
    "domainPolicy",
    "sharingNotPermitted",
];

/// A failed permissions change: its class and a redacted message for logs
/// and error texts.
#[derive(Debug, Clone)]
pub(crate) struct SharingError {
    pub kind: SharingFailure,
    pub detail: String,
}

impl SharingError {
    /// A failure before Google answered (token, network): `Other`.
    fn other(e: ToolError) -> Self {
        let detail = match e {
            ToolError::NotAuthorized(m)
            | ToolError::ResourceNotAuthorized(m)
            | ToolError::InvalidArguments(m)
            | ToolError::UnknownTool(m)
            | ToolError::Other(m) => m,
        };
        Self {
            kind: SharingFailure::Other,
            detail,
        }
    }
}

/// `OrgPolicy` for a 403 whose `reason` is a sharing policy one or whose
/// message mentions a sharing policy; `Other` otherwise, rate limits
/// included (gdrive-share-link D2).
pub(crate) fn classify_sharing_failure(
    status: StatusCode,
    reasons: &[&str],
    message: &str,
) -> SharingFailure {
    if status != StatusCode::FORBIDDEN {
        return SharingFailure::Other;
    }
    let lower = message.to_lowercase();
    let policy_reason = reasons.iter().any(|r| ORG_POLICY_REASONS.contains(r));
    let policy_message = lower.contains("polic") && lower.contains("shar");
    if policy_reason || policy_message {
        SharingFailure::OrgPolicy
    } else {
        SharingFailure::Other
    }
}

/// `files/<id>/permissions[/<permission>]`.
fn permissions_url(base: &Url, id: &str, permission: Option<&str>) -> Url {
    let mut url = file_url(base, id, false);
    {
        let mut segs = url.path_segments_mut().expect("http(s) API base");
        segs.push("permissions");
        if let Some(p) = permission {
            segs.push(p);
        }
    }
    url
}

/// Replace every non-empty secret in `text` with `<redacted>`.
fn redact(mut text: String, secrets: &[String]) -> String {
    for secret in secrets.iter().filter(|s| !s.is_empty()) {
        text = text.replace(secret.as_str(), "<redacted>");
    }
    text
}

/// A `multipart/related` body (metadata JSON + media) and its boundary.
fn multipart_related(metadata_json: &str, media_type: &str, content: &[u8]) -> (String, Vec<u8>) {
    let boundary = loop {
        let b = format!("agents-{:032x}", rand::random::<u128>());
        if !contains(content, b.as_bytes()) && !metadata_json.contains(&b) {
            break b;
        }
    };
    let mut body = format!(
        "--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{metadata_json}\r\n\
         --{boundary}\r\nContent-Type: {media_type}\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(content);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (boundary, body)
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_folder_query_escapes_quotes_and_backslashes() {
        assert_eq!(
            child_folder_query("root", "週報"),
            "'root' in parents and name = '週報' and mimeType = \
             'application/vnd.google-apps.folder' and trashed = false"
        );
        // A name trying to close the literal and add terms stays one literal.
        let q = child_folder_query("p1", r"x' or name contains 'y\");
        assert!(q.contains(r"name = 'x\' or name contains \'y\\'"), "{q}");
    }

    #[test]
    fn blank_lines_of_a_doc_export_are_halved() {
        for (blank, kept) in [(0, 0), (1, 1), (2, 1), (3, 2), (4, 2), (5, 3)] {
            let text = |n: usize| format!("A\n{}B", "\n".repeat(n));
            assert_eq!(undouble_blank_lines(&text(blank)), text(kept), "{blank}");
        }
        for (export, want) in [
            ("", ""),
            ("A", "A"),
            ("A\nB\n", "A\nB\n"),
            // Start and end of the text.
            ("\n\nA\n\n\n", "\nA\n\n"),
            // Each run is counted on its own.
            ("A\n\n\nB\n\n\n\n\nC", "A\n\nB\n\n\nC"),
            // A line of spaces is a paragraph with content.
            ("A\n\n\n \n\n\nB", "A\n\n \n\nB"),
            ("\u{feff}A\r\n\r\n\r\nB\r\n", "A\n\nB\n"),
        ] {
            assert_eq!(undouble_blank_lines(export), want, "{export:?}");
        }
    }

    #[test]
    fn export_formats() {
        assert_eq!(export_mime(GOOGLE_DOC), Some("text/plain"));
        assert_eq!(export_mime(GOOGLE_SHEET), Some("text/csv"));
        assert_eq!(export_mime(GOOGLE_SLIDES), Some("text/plain"));
        assert_eq!(export_mime("text/plain"), None);
    }

    #[test]
    fn file_ids_are_path_encoded() {
        let base = Url::parse("https://x/drive/v3/").unwrap();
        assert_eq!(
            file_url(&base, "a/../b?c", true).as_str(),
            "https://x/drive/v3/files/a%2F..%2Fb%3Fc/export"
        );
    }

    #[test]
    fn multipart_body_shape() {
        let (b, body) = multipart_related("{}", "text/plain", b"hello");
        let body = String::from_utf8(body).unwrap();
        assert!(body.starts_with(&format!("--{b}\r\n")));
        assert!(body.contains("\r\n\r\nhello\r\n"));
        assert!(body.ends_with(&format!("--{b}--\r\n")));
    }

    #[test]
    fn multipart_keeps_binary_content_byte_for_byte() {
        let content: Vec<u8> = (0..=255u8).chain(*b"\r\n--x\0").collect();
        let (b, body) = multipart_related(r#"{"mimeType":"x"}"#, XLSX, &content);
        let head = format!("Content-Type: {XLSX}\r\n\r\n");
        let start = body
            .windows(head.len())
            .position(|w| w == head.as_bytes())
            .unwrap()
            + head.len();
        let tail = format!("\r\n--{b}--\r\n");
        assert!(body.ends_with(tail.as_bytes()));
        assert_eq!(&body[start..body.len() - tail.len()], &content[..]);
    }

    #[test]
    fn office_exports() {
        assert_eq!(office_export(GOOGLE_DOC), Some((DOCX, "docx")));
        assert_eq!(office_export(GOOGLE_SHEET), Some((XLSX, "xlsx")));
        assert_eq!(office_export(GOOGLE_SLIDES), Some((PPTX, "pptx")));
        assert_eq!(office_export("application/vnd.google-apps.form"), None);
        assert_eq!(office_export(XLSX), None);
    }

    #[test]
    fn mime_from_extension() {
        assert_eq!(mime_for_name("訂貨單.XLSX"), XLSX);
        assert_eq!(mime_for_name("a.b.pdf"), "application/pdf");
        assert_eq!(mime_for_name("data.csv"), "text/csv");
        assert_eq!(mime_for_name("noext"), OCTET_STREAM);
        assert_eq!(mime_for_name("x.weird"), OCTET_STREAM);
    }

    #[test]
    fn conversion_targets() {
        assert_eq!(google_target(XLSX), Some(GOOGLE_SHEET));
        assert_eq!(google_target("text/csv"), Some(GOOGLE_SHEET));
        assert_eq!(google_target(DOCX), Some(GOOGLE_DOC));
        assert_eq!(google_target("text/plain"), Some(GOOGLE_DOC));
        assert_eq!(google_target(PPTX), Some(GOOGLE_SLIDES));
        assert_eq!(google_target("application/pdf"), None);
        assert_eq!(google_target("image/png"), None);
    }

    #[test]
    fn textual_types() {
        for m in [
            "",
            GOOGLE_DOC,
            GOOGLE_SHEET,
            "text/plain",
            "text/csv",
            "application/json",
        ] {
            assert!(is_textual(m), "{m}");
        }
        for m in [
            XLSX,
            DOCX,
            "application/pdf",
            "image/png",
            GOOGLE_SLIDES,
            OCTET_STREAM,
        ] {
            assert!(!is_textual(m), "{m}");
        }
    }

    #[test]
    fn download_names_are_safe() {
        assert_eq!(download_name("系統範本.xlsx", None), "系統範本.xlsx");
        assert_eq!(download_name("預算", Some("xlsx")), "預算.xlsx");
        assert_eq!(download_name("r.XLSX", Some("xlsx")), "r.XLSX");
        assert_eq!(download_name("../a/b", None), "_._a_b");
        assert_eq!(download_name(".bashrc", None), "_bashrc");
        assert_eq!(download_name("a\nb\0c\\d", None), "a_b_c_d");
        assert_eq!(download_name("  ", None), "file");
        assert_eq!(download_name("..", None), "_.");
        assert_eq!(download_name(".", None), "_");
        let long = download_name(&"字".repeat(100), Some("xlsx"));
        assert!(
            long.len() <= MAX_DOWNLOAD_NAME && long.ends_with(".xlsx"),
            "{long}"
        );
    }

    #[test]
    fn start_rows_come_from_the_response_range() {
        assert_eq!(start_row("'訂單'!A5:C20"), 5);
        assert_eq!(start_row("Sheet1!A1:Z1000"), 1);
        assert_eq!(start_row("'a!b'!B12:C"), 12);
        assert_eq!(start_row("'x'"), 1);
        assert_eq!(start_row("Sheet1"), 1);
        assert_eq!(start_row("Sheet1!A:C"), 1);
        assert_eq!(start_row("$B$7:$C$9"), 7);
        assert_eq!(start_row(""), 1);
    }

    #[test]
    fn sheet_titles_are_quoted_for_a1() {
        assert_eq!(a1_sheet("訂單"), "'訂單'");
        assert_eq!(a1_sheet("My Sheet"), "'My Sheet'");
        assert_eq!(a1_sheet("Bob's"), "'Bob''s'");
    }

    #[test]
    fn sheets_urls_encode_ids_and_ranges() {
        let base = Url::parse("https://x/sheets/v4/").unwrap();
        let url = sheets_url(&base, "s/1", &["values", "'A b'!A1:C2"]);
        assert!(
            url.as_str()
                .starts_with("https://x/sheets/v4/spreadsheets/s%2F1/values/"),
            "{url}"
        );
        let last = url.path_segments().unwrap().next_back().unwrap();
        assert!(!last.contains(' ') && last.contains("A1:C2"), "{last}");
    }

    #[test]
    fn value_ranges_become_strings() {
        let v: ValueRange =
            serde_json::from_str(r#"{"range":"'s'!A3:B4","values":[["a",1],[],[null,true]]}"#)
                .unwrap();
        let v: SheetValues = v.into();
        assert_eq!(v.start_row, 3);
        assert_eq!(
            v.rows,
            vec![
                vec!["a".to_owned(), "1".to_owned()],
                vec![],
                vec![String::new(), "true".to_owned()]
            ]
        );
        let empty: ValueRange = serde_json::from_str(r#"{"range":"'s'!A1:Z1000"}"#).unwrap();
        assert!(SheetValues::from(empty).rows.is_empty());
    }

    #[test]
    fn sharing_failures_are_classified() {
        use SharingFailure::{OrgPolicy, Other};
        let f = StatusCode::FORBIDDEN;
        assert_eq!(
            classify_sharing_failure(f, &["publishOutNotPermitted"], ""),
            OrgPolicy
        );
        assert_eq!(
            classify_sharing_failure(f, &["", "cannotShareTeamDriveWithNonGoogleAccounts"], "x"),
            OrgPolicy
        );
        assert_eq!(
            classify_sharing_failure(f, &["unknown"], "Blocked by the Sharing Policy of x"),
            OrgPolicy
        );
        assert_eq!(
            classify_sharing_failure(f, &["sharingRateLimitExceeded"], "Rate limit"),
            Other
        );
        assert_eq!(classify_sharing_failure(f, &[], ""), Other);
        assert_eq!(
            classify_sharing_failure(
                StatusCode::BAD_REQUEST,
                &["publishOutNotPermitted"],
                "sharing policy"
            ),
            Other
        );
    }

    #[test]
    fn permission_urls() {
        let base = Url::parse("https://x/drive/v3/").unwrap();
        assert_eq!(
            permissions_url(&base, "f/1", None).as_str(),
            "https://x/drive/v3/files/f%2F1/permissions"
        );
        assert_eq!(
            permissions_url(&base, "f1", Some(ANYONE_WITH_LINK)).as_str(),
            "https://x/drive/v3/files/f1/permissions/anyoneWithLink"
        );
    }

    #[test]
    fn redaction_scrubs_every_secret_and_ignores_empty_ones() {
        let secrets = [
            "ya29.token".to_owned(),
            String::new(),
            "1//refresh".to_owned(),
        ];
        let out = redact("bad ya29.token and 1//refresh and csec".into(), &secrets);
        assert_eq!(out, "bad <redacted> and <redacted> and csec");
    }
}
