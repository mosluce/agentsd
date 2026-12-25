//! The agent page's "Google services" tab (connectors-to-console): Google
//! Drive and Google Calendar status and actions for one agent.
//!
//! The console reaches the connectors only through [`GoogleConnectors`]
//! (design D1), implemented by the daemon over the Drive and Calendar
//! services; `agents-web` does not depend on the connector crates.
//!
//! Connect and "Add files" are POSTs that answer with a 303 to a short-lived
//! signed link of the connector, which leads through Google and back to this
//! tab with `?google=<outcome>` (D2, D3). The other actions run here and
//! come back with a flash message.

use std::sync::Arc;

use agents_core::AgentSpec;
pub use agents_store::{DriveKindFilter, DriveSort};
use agents_store::{EventDetail, GoogleService, NewSecurityEvent, SecurityEventKind};
use askama::Template;
use async_trait::async_trait;
use axum::extract::{Path, RawForm, RawQuery};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use chrono::{DateTime, Utc};

use super::Message;
use super::agents::{AgentHead, AgentTab, agent_head, find, google_tab, record};
use super::view::{self, Flash, FormErrors, Shell, render};
use super::workspace::Ws;
use crate::signed_link::{RESULT_PARAM, results};

// ----- the connectors -------------------------------------------------------------

/// Drive's MIME type for folders.
const DRIVE_FOLDER_MIME: &str = "application/vnd.google-apps.folder";

/// One file of an agent's Drive allow-list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveFileView {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    /// Created by the agent through the connector (otherwise picked).
    pub created_by_agent: bool,
    /// Shared by link ("anyone with the link can view") as set by the
    /// platform (gdrive-share-link D7); changes made directly in Drive are
    /// not reflected.
    pub link_shared: bool,
    pub added_at: DateTime<Utc>,
}

/// An agent's Google Drive state with one page of its allow-list
/// (console-drive-list-paging D4).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DriveState {
    /// The `gdrive` connector is enabled for the agent.
    pub enabled: bool,
    /// An authorization is stored.
    pub connected: bool,
    /// The page's entries, at most [`DRIVE_PAGE_SIZE`].
    pub files: Vec<DriveFileView>,
    /// Entries in the whole allow-list.
    pub total: u64,
    /// Entries matching the query's filter.
    pub matched: u64,
    /// The page shown, 1-based, clamped to `1..=pages`.
    pub page: u64,
    pub pages: u64,
}

/// Entries per page of the allow-list (the connector's
/// `CONSOLE_PAGE_SIZE`).
pub const DRIVE_PAGE_SIZE: u64 = 25;

/// Longest name search the tab keeps, in characters.
const MAX_DRIVE_QUERY_CHARS: usize = 100;

const PARAM_Q: &str = "drive_q";
const PARAM_KIND: &str = "drive_kind";
const PARAM_SORT: &str = "drive_sort";
const PARAM_PAGE: &str = "drive_page";

const KINDS: [(DriveKindFilter, &str); 3] = [
    (DriveKindFilter::All, "all"),
    (DriveKindFilter::File, "file"),
    (DriveKindFilter::Folder, "folder"),
];

const SORTS: [(DriveSort, &str); 4] = [
    (DriveSort::AddedDesc, "added_desc"),
    (DriveSort::AddedAsc, "added_asc"),
    (DriveSort::NameAsc, "name_asc"),
    (DriveSort::NameDesc, "name_desc"),
];

/// How the tab shows the allow-list: name search, kind, order and page,
/// carried in `drive_*` URL parameters (console-drive-list-paging D5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveListQuery {
    /// Trimmed, at most 100 characters; empty matches everything.
    pub name: String,
    pub kind: DriveKindFilter,
    pub sort: DriveSort,
    /// 1-based; the connector clamps it to the pages there are.
    pub page: u64,
}

impl Default for DriveListQuery {
    fn default() -> Self {
        Self {
            name: String::new(),
            kind: DriveKindFilter::All,
            sort: DriveSort::AddedDesc,
            page: 1,
        }
    }
}

impl DriveListQuery {
    /// From `drive_*` pairs; unknown values fall back to the defaults.
    fn from_pairs<K, V>(pairs: impl Iterator<Item = (K, V)>) -> Self
    where
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let mut q = Self::default();
        for (k, v) in pairs {
            let v = v.as_ref();
            match k.as_ref() {
                PARAM_Q => q.name = v.trim().chars().take(MAX_DRIVE_QUERY_CHARS).collect(),
                PARAM_KIND => {
                    q.kind = KINDS
                        .iter()
                        .find(|(_, s)| *s == v)
                        .map_or(DriveKindFilter::All, |(k, _)| *k);
                }
                PARAM_SORT => {
                    q.sort = SORTS
                        .iter()
                        .find(|(_, s)| *s == v)
                        .map_or(DriveSort::AddedDesc, |(s, _)| *s);
                }
                PARAM_PAGE => q.page = v.parse::<u64>().ok().filter(|p| *p > 0).unwrap_or(1),
                _ => {}
            }
        }
        // `trim` again: truncation may leave trailing spaces.
        q.name = q.name.trim_end().to_owned();
        q
    }

    /// From a page's query string (other parameters are ignored).
    pub fn from_query(raw: &str) -> Self {
        Self::from_pairs(url::form_urlencoded::parse(raw.as_bytes()))
    }

    /// From a form body carrying the view's hidden fields.
    pub fn from_form(body: &[u8]) -> Self {
        Self::from_pairs(url::form_urlencoded::parse(body))
    }

    /// Whether any condition narrows the list (the order and page don't).
    pub fn filtered(&self) -> bool {
        !self.name.is_empty() || self.kind != DriveKindFilter::All
    }

    fn kind_value(&self) -> &'static str {
        KINDS
            .iter()
            .find(|(k, _)| *k == self.kind)
            .map_or("all", |(_, s)| s)
    }

    fn sort_value(&self) -> &'static str {
        SORTS
            .iter()
            .find(|(s, _)| *s == self.sort)
            .map_or("added_desc", |(_, s)| s)
    }

    /// The `drive_*` parameters that differ from the defaults, for `page`.
    pub fn params(&self, page: u64) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        if !self.name.is_empty() {
            out.push((PARAM_Q, self.name.clone()));
        }
        if self.kind != DriveKindFilter::All {
            out.push((PARAM_KIND, self.kind_value().to_owned()));
        }
        if self.sort != DriveSort::AddedDesc {
            out.push((PARAM_SORT, self.sort_value().to_owned()));
        }
        if page > 1 {
            out.push((PARAM_PAGE, page.to_string()));
        }
        out
    }

    /// `?drive_…` for `page` (empty for the default view).
    pub fn query_string(&self, page: u64) -> String {
        let params = self.params(page);
        if params.is_empty() {
            return String::new();
        }
        let mut s = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in &params {
            s.append_pair(k, v);
        }
        format!("?{}", s.finish())
    }

    /// `base` showing `page` of this view, at the Drive section.
    pub fn url(&self, base: &str, page: u64) -> String {
        format!("{base}{}#drive", self.query_string(page))
    }

    /// The page of `all` this query shows, with the counts, as the
    /// connector computes it in SQL: names matched and ordered with ASCII
    /// letters case-insensitively, ties broken on the id. For stand-ins of
    /// [`GoogleConnectors`]; `enabled` and `connected` are left false.
    pub fn apply(&self, all: Vec<DriveFileView>) -> DriveState {
        let total = all.len() as u64;
        let needle = self.name.to_ascii_lowercase();
        let mut files: Vec<DriveFileView> = all
            .into_iter()
            .filter(|f| needle.is_empty() || f.name.to_ascii_lowercase().contains(&needle))
            .filter(|f| match self.kind {
                DriveKindFilter::All => true,
                DriveKindFilter::File => f.mime_type != DRIVE_FOLDER_MIME,
                DriveKindFilter::Folder => f.mime_type == DRIVE_FOLDER_MIME,
            })
            .collect();
        let by_name = |a: &DriveFileView, b: &DriveFileView| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
                .then_with(|| a.id.cmp(&b.id))
        };
        let by_added = |a: &DriveFileView, b: &DriveFileView| {
            a.added_at.cmp(&b.added_at).then_with(|| a.id.cmp(&b.id))
        };
        match self.sort {
            DriveSort::AddedDesc => files.sort_by(|a, b| by_added(b, a)),
            DriveSort::AddedAsc => files.sort_by(by_added),
            DriveSort::NameAsc => files.sort_by(by_name),
            DriveSort::NameDesc => files.sort_by(|a, b| by_name(b, a)),
        }
        let matched = files.len() as u64;
        let pages = matched.div_ceil(DRIVE_PAGE_SIZE).max(1);
        let page = self.page.clamp(1, pages);
        let skip = usize::try_from((page - 1) * DRIVE_PAGE_SIZE).unwrap_or(usize::MAX);
        let files = files
            .into_iter()
            .skip(skip)
            .take(DRIVE_PAGE_SIZE as usize)
            .collect();
        DriveState {
            enabled: false,
            connected: false,
            files,
            total,
            matched,
            page,
            pages,
        }
    }
}

/// An agent's Google Calendar state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CalendarState {
    /// The `gcal` connector is enabled for the agent.
    pub enabled: bool,
    /// An authorization is stored.
    pub connected: bool,
    /// The agent's recorded calendars, oldest first (kept after
    /// disconnecting; gcal-multi-calendar D7).
    pub calendars: Vec<CalendarEntry>,
}

/// One calendar recorded for an agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarEntry {
    /// Google's calendar id (contains `@`).
    pub calendar_id: String,
    pub name: String,
    pub is_default: bool,
}

/// Why a Google action failed, as far as the console explains it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GoogleError {
    /// The platform does not offer this Google service.
    #[error("not available on this platform")]
    NotAvailable,
    /// The action needs a connection the agent does not have.
    #[error("not connected")]
    NotConnected,
    /// The calendar name is empty, too long or has control characters.
    #[error("invalid calendar name")]
    InvalidName,
    /// Another calendar of the agent already has this name.
    #[error("duplicate calendar name")]
    DuplicateName,
    /// The calendar id is not one of the agent's calendars.
    #[error("calendar not found")]
    CalendarNotFound,
    /// The calendar no longer exists or is not accessible; it was removed
    /// from the agent's records.
    #[error("calendar gone")]
    CalendarGone,
    /// Anything else (Google, storage); logged by the implementation.
    #[error("{0}")]
    Failed(String),
}

/// Result of disconnecting Google Drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriveDisconnected {
    pub had_credential: bool,
    /// Revoking the token at Google failed (the local data is gone anyway).
    pub revocation_failed: bool,
}

/// Google Drive and Google Calendar operations for one agent, as the
/// console needs them. Connect operations enable the agent's connector
/// first; disconnect operations turn it off (D6). Implementations must act
/// only on `agent` (resolved through its own tenant).
#[async_trait]
pub trait GoogleConnectors: Send + Sync {
    /// The platform offers Google Drive (`[google]`).
    fn drive_available(&self) -> bool;
    /// The platform offers Google Calendar (`[google] calendar = true`).
    fn calendar_available(&self) -> bool;

    /// Drive state with the page of the allow-list `list` asks for (the
    /// page clamped to the pages there are; no Google request).
    async fn drive_state(
        &self,
        agent: &AgentSpec,
        list: &DriveListQuery,
    ) -> Result<DriveState, GoogleError>;
    async fn calendar_state(&self, agent: &AgentSpec) -> Result<CalendarState, GoogleError>;

    /// Enables Drive for `agent` and returns the signed link that starts the
    /// OAuth flow, coming back to `return_to`.
    async fn drive_connect(
        &self,
        agent: &AgentSpec,
        user_id: &str,
        return_to: &str,
    ) -> Result<String, GoogleError>;
    /// The signed link that opens the Picker for a connected `agent`.
    async fn drive_add_files(
        &self,
        agent: &AgentSpec,
        user_id: &str,
        return_to: &str,
    ) -> Result<String, GoogleError>;
    /// Removes files from `agent`'s allow-list only; returns how many.
    async fn drive_remove_files(
        &self,
        agent: &AgentSpec,
        file_ids: &[String],
    ) -> Result<u64, GoogleError>;
    /// Deletes the credential and allow-list, revokes the token at Google
    /// and turns Drive off for `agent`.
    async fn drive_disconnect(&self, agent: &AgentSpec) -> Result<DriveDisconnected, GoogleError>;

    /// Enables Calendar for `agent` and returns the signed link that starts
    /// the OAuth flow. Connecting creates no calendar; the agent creates
    /// them when it needs them (gcal-multi-calendar D2).
    async fn calendar_connect(
        &self,
        agent: &AgentSpec,
        user_id: &str,
        return_to: &str,
    ) -> Result<String, GoogleError>;
    /// Renames one of the agent's calendars at Google; returns the new name.
    async fn calendar_rename(
        &self,
        agent: &AgentSpec,
        calendar_id: &str,
        name: &str,
    ) -> Result<String, GoogleError>;
    /// Makes `calendar_id` the agent's default calendar (store only).
    async fn calendar_set_default(
        &self,
        agent: &AgentSpec,
        calendar_id: &str,
    ) -> Result<(), GoogleError>;
    /// Removes `calendar_id` from the agent's records (the calendar stays
    /// in Google).
    async fn calendar_remove(
        &self,
        agent: &AgentSpec,
        calendar_id: &str,
    ) -> Result<(), GoogleError>;
    /// Deletes the credential (the calendar stays in Google) and turns
    /// Calendar off for `agent`. Returns whether a credential existed.
    async fn calendar_disconnect(&self, agent: &AgentSpec) -> Result<bool, GoogleError>;
}

// ----- the tab -------------------------------------------------------------------

/// Longest calendar name the console accepts (the connector's limit).
const MAX_CALENDAR_NAME: usize = super::MAX_CALENDAR_NAME_CHARS;
/// Most files one "Remove selected" may name.
const MAX_REMOVE: usize = 500;

/// An outcome shown at the top of the tab (from `?google=`).
pub struct ResultAlert {
    pub tone: &'static str,
    pub icon: &'static str,
    pub text: String,
}

pub struct FileRow {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub source: String,
    pub added: String,
    pub open_url: String,
    /// Shows the "shared by link" badge (gdrive-share-link D7).
    pub link_shared: bool,
}

/// One option of the list's kind or order select.
pub struct DriveChoice {
    pub value: &'static str,
    pub label: String,
    pub selected: bool,
}

pub struct DriveView {
    pub connected: bool,
    /// The page's entries.
    pub files: Vec<FileRow>,
    /// Entries in the whole allow-list (the filter form, counts and pages
    /// show only when there are some).
    pub total: u64,
    /// "N items" or "M of N items match".
    pub summary: String,
    /// A search or kind narrows the list.
    pub filtered: bool,
    /// The name search, for the form.
    pub q: String,
    pub kinds: Vec<DriveChoice>,
    pub sorts: Vec<DriveChoice>,
    pub prev_url: Option<String>,
    pub next_url: Option<String>,
    pub page_label: String,
    /// The default view.
    pub clear_url: String,
    /// The view's `drive_*` parameters, carried by the remove form.
    pub hidden: Vec<(&'static str, String)>,
    /// The agent's "files it creates are shared by link" default
    /// (gdrive-share-link D7).
    pub link_sharing_default: bool,
}

pub struct CalendarRow {
    /// Google's calendar id, percent-encoded for use as a path segment.
    pub path_id: String,
    /// The rename field's value (the posted one after a rejected name).
    pub name: String,
    pub recorded_name: String,
    pub is_default: bool,
    pub error: Option<String>,
}

pub struct CalendarView {
    pub connected: bool,
    pub calendars: Vec<CalendarRow>,
}

#[derive(Template)]
#[template(path = "console/agent_google.html")]
pub struct AgentGooglePage {
    pub shell: Shell,
    pub ws_url: String,
    pub head: AgentHead,
    pub errors: FormErrors,
    /// `/console/w/{ws}/agents/{agent}/google`.
    pub action: String,
    pub result: Option<ResultAlert>,
    pub drive: Option<DriveView>,
    pub calendar: Option<CalendarView>,
    pub max_name: usize,
}

fn tab_path(slug: &str) -> String {
    format!("/agents/{slug}/google")
}

/// The tab's connectors and the agent, or the 404 page: no Google service
/// on the platform, or no such agent in this workspace.
async fn target(
    ws: &Ws,
    slug: &str,
) -> Result<(Arc<dyn GoogleConnectors>, AgentSpec), Box<Response>> {
    let Some(google) = google_tab(ws) else {
        return Err(Box::new(ws.not_found().await));
    };
    let Some(spec) = find(ws, slug) else {
        return Err(Box::new(ws.not_found().await));
    };
    Ok((google, spec))
}

/// The alert for a known `?google=` outcome; unknown values show nothing.
fn result_alert(ws: &Ws, raw: Option<&str>) -> Option<ResultAlert> {
    let value = raw.and_then(|q| {
        url::form_urlencoded::parse(q.as_bytes())
            .find(|(k, _)| k == RESULT_PARAM)
            .map(|(_, v)| v.into_owned())
    })?;
    let tr = ws.tr();
    let (tone, text) = match value.as_str() {
        results::DRIVE_CONNECTED => ("success", tr.t("agents-google-result-drive-connected")),
        results::DRIVE_FILES_ADDED => ("success", tr.t("agents-google-result-drive-files-added")),
        results::DRIVE_CANCELLED => ("info", tr.t("agents-google-result-drive-cancelled")),
        results::DRIVE_ERROR => ("danger", tr.t("agents-google-result-drive-error")),
        results::CALENDAR_CONNECTED => ("success", tr.t("agents-google-result-calendar-connected")),
        results::CALENDAR_CANCELLED => ("info", tr.t("agents-google-result-calendar-cancelled")),
        results::CALENDAR_ERROR => ("danger", tr.t("agents-google-result-calendar-error")),
        _ => return None,
    };
    Some(ResultAlert {
        tone,
        icon: view::tone_icon(tone),
        text,
    })
}

/// A rejected calendar name: which calendar, the posted value and the error.
struct RejectedName {
    calendar_id: String,
    value: String,
    message: Message,
}

/// Renders the tab. `rejected` overrides one calendar's name field after a
/// rejected rename.
async fn render_page(
    ws: &Ws,
    slug: &str,
    status: StatusCode,
    query: Option<&str>,
    rejected: Option<RejectedName>,
) -> Response {
    let (google, spec) = match target(ws, slug).await {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    let r = match record(ws, slug).await {
        Ok(Some(r)) => r,
        Ok(None) => return ws.not_found().await,
        Err(e) => return ws.internal_error(&e).await,
    };
    let tr = ws.tr();
    let base = ws.url(&tab_path(slug));
    let drive = if google.drive_available() {
        let link_sharing_default = match stored_link_sharing_default(ws, &spec).await {
            Ok(v) => v,
            Err(e) => return ws.internal_error(&e).await,
        };
        let list = query.map(DriveListQuery::from_query).unwrap_or_default();
        match google.drive_state(&spec, &list).await {
            Ok(s) => Some(DriveView {
                connected: s.connected,
                link_sharing_default,
                total: s.total,
                summary: if list.filtered() {
                    tr.n2(
                        "agents-google-drive-count-matched",
                        "matched",
                        s.matched,
                        "total",
                        s.total,
                    )
                } else {
                    tr.n("agents-google-drive-count", "total", s.total)
                },
                filtered: list.filtered(),
                q: list.name.clone(),
                kinds: KINDS
                    .iter()
                    .map(|(k, v)| DriveChoice {
                        value: v,
                        label: tr.t(&format!("agents-google-drive-filter-kind-{v}")),
                        selected: *k == list.kind,
                    })
                    .collect(),
                sorts: SORTS
                    .iter()
                    .map(|(o, v)| DriveChoice {
                        value: v,
                        label: tr.t(&format!("agents-google-drive-sort-{}", v.replace('_', "-"))),
                        selected: *o == list.sort,
                    })
                    .collect(),
                prev_url: (s.page > 1).then(|| list.url(&base, s.page - 1)),
                next_url: (s.page < s.pages).then(|| list.url(&base, s.page + 1)),
                page_label: tr.t2(
                    "agents-google-drive-page",
                    "page",
                    s.page,
                    "pages",
                    s.pages.max(1),
                ),
                clear_url: DriveListQuery::default().url(&base, 1),
                hidden: list.params(s.page),
                files: s
                    .files
                    .into_iter()
                    .map(|f| FileRow {
                        kind: tr.t(if f.mime_type == DRIVE_FOLDER_MIME {
                            "agents-google-drive-kind-folder"
                        } else {
                            "agents-google-drive-kind-file"
                        }),
                        open_url: format!("https://drive.google.com/open?id={}", f.id),
                        source: tr.t(if f.created_by_agent {
                            "agents-google-drive-source-created"
                        } else {
                            "agents-google-drive-source-picked"
                        }),
                        added: view::date(f.added_at),
                        link_shared: f.link_shared,
                        id: f.id,
                        name: f.name,
                    })
                    .collect(),
            }),
            Err(e) => return ws.internal_error(&e).await,
        }
    } else {
        None
    };
    let mut errors = FormErrors::default();
    let calendar = if google.calendar_available() {
        match google.calendar_state(&spec).await {
            Ok(s) => {
                let mut rejected = rejected;
                let calendars = s
                    .calendars
                    .into_iter()
                    .enumerate()
                    .map(|(i, c)| {
                        let (name, error) = match rejected
                            .take_if(|x| x.calendar_id == c.calendar_id)
                        {
                            Some(x) => {
                                errors.add(&format!("calendar-name-{}", i + 1), x.message.clone());
                                (x.value, Some(tr.msg(&x.message)))
                            }
                            None => (c.name.clone(), None),
                        };
                        CalendarRow {
                            path_id: encode_segment(&c.calendar_id),
                            name,
                            recorded_name: c.name,
                            is_default: c.is_default,
                            error,
                        }
                    })
                    .collect();
                Some(CalendarView {
                    connected: s.connected,
                    calendars,
                })
            }
            Err(e) => return ws.internal_error(&e).await,
        }
    } else {
        None
    };
    let head = match agent_head(ws, &r, AgentTab::Google, None).await {
        Ok(h) => h,
        Err(resp) => return *resp,
    };
    let st = match ws.status().await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    let result = result_alert(ws, query);
    render(
        status,
        &AgentGooglePage {
            shell: ws.shell("agents", &st).await,
            ws_url: ws.url(""),
            head,
            errors,
            action: ws.url(&tab_path(slug)),
            result,
            drive,
            calendar,
            max_name: MAX_CALENDAR_NAME,
        },
    )
}

/// `GET /console/w/{ws}/agents/{agent}/google`.
pub(crate) async fn page(
    ws: Ws,
    Path((_, slug)): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> Response {
    render_page(&ws, &slug, StatusCode::OK, query.as_deref(), None).await
}

/// The `google_disconnected` event of `agent` (connections are recorded by
/// the connectors' OAuth callbacks, where they are stored).
fn google_event(ws: &Ws, service: GoogleService, agent: &AgentSpec) -> NewSecurityEvent {
    ws.event(SecurityEventKind::GoogleDisconnected)
        .detail(EventDetail {
            google_service: Some(service),
            agent: Some(agent.id.to_string()),
            ..EventDetail::default()
        })
}

/// Back to the tab with a one-time message.
async fn back(ws: &Ws, slug: &str, flash: Flash) -> Response {
    ws.redirect_with(&tab_path(slug), flash).await
}

/// The flash for an action that failed.
async fn failed(ws: &Ws, slug: &str, e: GoogleError) -> Response {
    failed_to(ws, &tab_path(slug), e).await
}

/// [`failed`], back to `suffix` (a view of the tab).
async fn failed_to(ws: &Ws, suffix: &str, e: GoogleError) -> Response {
    let key = match e {
        GoogleError::NotAvailable => return ws.not_found().await,
        GoogleError::NotConnected => "agents-google-flash-not-connected",
        GoogleError::CalendarNotFound => return ws.not_found().await,
        GoogleError::CalendarGone => "agents-google-flash-calendar-gone",
        GoogleError::DuplicateName => "agents-google-flash-duplicate-name",
        GoogleError::InvalidName => "agents-google-flash-failed",
        GoogleError::Failed(_) => "agents-google-flash-failed",
    };
    ws.redirect_with(suffix, Flash::warning(Message::new(key)))
        .await
}

/// The values of `name` in a form body.
fn form_values(body: &[u8], name: &str) -> Vec<String> {
    url::form_urlencoded::parse(body)
        .filter(|(k, _)| k == name)
        .map(|(_, v)| v.into_owned())
        .collect()
}

/// A Drive file id as Google issues them.
fn valid_file_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 256
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// A calendar name the console accepts, trimmed; `None` when invalid.
fn clean_name(raw: &str) -> Option<String> {
    let name = raw.trim();
    (!name.is_empty()
        && name.chars().count() <= MAX_CALENDAR_NAME
        && !name.chars().any(char::is_control))
    .then(|| name.to_owned())
}

/// The tab again (422) with the rejected name of `calendar_id` and its
/// error.
async fn rejected_name(
    ws: &Ws,
    slug: &str,
    calendar_id: String,
    raw: String,
    message: Message,
) -> Response {
    render_page(
        ws,
        slug,
        StatusCode::UNPROCESSABLE_ENTITY,
        None,
        Some(RejectedName {
            calendar_id,
            value: raw,
            message,
        }),
    )
    .await
}

/// A calendar id as a single path segment: everything but unreserved ASCII
/// is percent-encoded (Google ids contain `@`).
fn encode_segment(id: &str) -> String {
    let mut out = String::with_capacity(id.len());
    for b in id.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `POST .../google/drive/connect`: enable Drive and go to Google.
pub(crate) async fn drive_connect(ws: Ws, Path((_, slug)): Path<(String, String)>) -> Response {
    let (google, spec) = match target(&ws, &slug).await {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    if !google.drive_available() {
        return ws.not_found().await;
    }
    let back_to = ws.url(&tab_path(&slug));
    match google
        .drive_connect(&spec, &ws.session.user_id, &back_to)
        .await
    {
        Ok(url) => Redirect::to(&url).into_response(),
        Err(e) => failed(&ws, &slug, e).await,
    }
}

/// `POST .../google/drive/pick`: open the Picker to add files.
pub(crate) async fn drive_pick(ws: Ws, Path((_, slug)): Path<(String, String)>) -> Response {
    let (google, spec) = match target(&ws, &slug).await {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    if !google.drive_available() {
        return ws.not_found().await;
    }
    let back_to = ws.url(&tab_path(&slug));
    match google
        .drive_add_files(&spec, &ws.session.user_id, &back_to)
        .await
    {
        Ok(url) => Redirect::to(&url).into_response(),
        Err(e) => failed(&ws, &slug, e).await,
    }
}

/// `POST .../google/drive/remove`: remove the selected files (`file`, one
/// per checkbox) from the agent's allow-list only.
pub(crate) async fn drive_remove(
    ws: Ws,
    Path((_, slug)): Path<(String, String)>,
    RawForm(body): RawForm,
) -> Response {
    let (google, spec) = match target(&ws, &slug).await {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    if !google.drive_available() {
        return ws.not_found().await;
    }
    // Back to the view the form was on; a page emptied by the removal is
    // clamped when shown (console-drive-list-paging D6).
    let list = DriveListQuery::from_form(&body);
    let view = format!("{}{}#drive", tab_path(&slug), list.query_string(list.page));
    let ids: Vec<String> = form_values(&body, "file")
        .into_iter()
        .filter(|id| valid_file_id(id))
        .take(MAX_REMOVE)
        .collect();
    if ids.is_empty() {
        return ws
            .redirect_with(
                &view,
                Flash::warning(Message::new("agents-google-flash-none-selected")),
            )
            .await;
    }
    match google.drive_remove_files(&spec, &ids).await {
        Ok(n) => {
            ws.redirect_with(
                &view,
                Flash::success(
                    Message::new("agents-google-flash-removed")
                        .num("count", i64::try_from(n).unwrap_or(i64::MAX)),
                ),
            )
            .await
        }
        Err(e) => failed_to(&ws, &view, e).await,
    }
}

/// The agent's Drive link sharing default; an agent without a row (gone
/// meanwhile) reads as off, like the connector (gdrive-share-link D2).
async fn stored_link_sharing_default(
    ws: &Ws,
    spec: &AgentSpec,
) -> Result<bool, agents_store::StoreError> {
    Ok(ws
        .store()
        .drive_link_sharing_default(spec.key)
        .await?
        .unwrap_or(false))
}

/// `POST .../google/drive/link-sharing` (`enabled=1` checked, absent off):
/// sets whether files the agent creates from now on are shared by link
/// (gdrive-share-link D7). Files created earlier keep their sharing. A
/// change is recorded as `drive_link_sharing_default_changed` with the
/// client IP (D6); saving the same value records nothing.
pub(crate) async fn drive_link_sharing(
    ws: Ws,
    Path((_, slug)): Path<(String, String)>,
    RawForm(body): RawForm,
) -> Response {
    let (google, spec) = match target(&ws, &slug).await {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    if !google.drive_available() {
        return ws.not_found().await;
    }
    let enabled = form_values(&body, "enabled").iter().any(|v| v == "1");
    let before = match stored_link_sharing_default(&ws, &spec).await {
        Ok(v) => v,
        Err(e) => return ws.internal_error(&e).await,
    };
    match ws
        .store()
        .set_drive_link_sharing_default(spec.key, enabled)
        .await
    {
        Ok(true) => {}
        Ok(false) => return ws.not_found().await,
        Err(e) => return ws.internal_error(&e).await,
    }
    if before != enabled {
        tracing::info!(tenant = %spec.tenant_id, agent = %spec.id, enabled, "Drive link sharing default changed from the console");
        let event = NewSecurityEvent::drive_link_sharing_default_changed(spec.id.as_str(), enabled)
            .tenant(ws.tenant.id)
            .actor(ws.session.user_id.clone())
            .ip(ws.ctx.client_ip);
        ws.record(event);
    }
    let key = if enabled {
        "agents-google-flash-link-sharing-on"
    } else {
        "agents-google-flash-link-sharing-off"
    };
    back(&ws, &slug, Flash::success(Message::new(key))).await
}

/// `POST .../google/drive/disconnect`.
pub(crate) async fn drive_disconnect(ws: Ws, Path((_, slug)): Path<(String, String)>) -> Response {
    let (google, spec) = match target(&ws, &slug).await {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    if !google.drive_available() {
        return ws.not_found().await;
    }
    match google.drive_disconnect(&spec).await {
        Ok(d) => {
            if d.had_credential {
                ws.record(google_event(&ws, GoogleService::Drive, &spec));
            }
            let flash = if d.revocation_failed {
                Flash::warning(Message::new("agents-google-flash-drive-revoke-failed"))
            } else {
                Flash::success(Message::new("agents-google-flash-drive-disconnected"))
            };
            back(&ws, &slug, flash).await
        }
        Err(e) => failed(&ws, &slug, e).await,
    }
}

/// `POST .../google/calendar/connect`: enable Calendar and go to Google.
/// Connecting creates no calendar (gcal-multi-calendar D2).
pub(crate) async fn calendar_connect(ws: Ws, Path((_, slug)): Path<(String, String)>) -> Response {
    let (google, spec) = match target(&ws, &slug).await {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    if !google.calendar_available() {
        return ws.not_found().await;
    }
    let back_to = ws.url(&tab_path(&slug));
    match google
        .calendar_connect(&spec, &ws.session.user_id, &back_to)
        .await
    {
        Ok(url) => Redirect::to(&url).into_response(),
        Err(e) => failed(&ws, &slug, e).await,
    }
}

/// `POST .../google/calendar/{calendar_id}/rename` (`name`).
pub(crate) async fn calendar_rename(
    ws: Ws,
    Path((_, slug, calendar_id)): Path<(String, String, String)>,
    RawForm(body): RawForm,
) -> Response {
    let (google, spec) = match target(&ws, &slug).await {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    if !google.calendar_available() {
        return ws.not_found().await;
    }
    let raw = form_values(&body, "name")
        .into_iter()
        .next()
        .unwrap_or_default();
    let invalid = || Message::new("agents-google-error-name").num("max", MAX_CALENDAR_NAME as i64);
    let Some(name) = clean_name(&raw) else {
        // Unknown calendars are a 404 even when the name is bad.
        return match google.calendar_state(&spec).await {
            Ok(s) if s.calendars.iter().any(|c| c.calendar_id == calendar_id) => {
                rejected_name(&ws, &slug, calendar_id, raw, invalid()).await
            }
            Ok(_) => ws.not_found().await,
            Err(e) => failed(&ws, &slug, e).await,
        };
    };
    match google.calendar_rename(&spec, &calendar_id, &name).await {
        Ok(n) => {
            back(
                &ws,
                &slug,
                Flash::success(
                    Message::new("agents-google-flash-calendar-renamed").text("name", n),
                ),
            )
            .await
        }
        Err(GoogleError::InvalidName) => {
            rejected_name(&ws, &slug, calendar_id, raw, invalid()).await
        }
        Err(GoogleError::DuplicateName) => {
            let msg = Message::new("agents-google-error-duplicate-name");
            rejected_name(&ws, &slug, calendar_id, raw, msg).await
        }
        Err(e) => failed(&ws, &slug, e).await,
    }
}

/// `POST .../google/calendar/{calendar_id}/default`.
pub(crate) async fn calendar_default(
    ws: Ws,
    Path((_, slug, calendar_id)): Path<(String, String, String)>,
) -> Response {
    let (google, spec) = match target(&ws, &slug).await {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    if !google.calendar_available() {
        return ws.not_found().await;
    }
    match google.calendar_set_default(&spec, &calendar_id).await {
        Ok(()) => {
            back(
                &ws,
                &slug,
                Flash::success(Message::new("agents-google-flash-calendar-default")),
            )
            .await
        }
        Err(e) => failed(&ws, &slug, e).await,
    }
}

/// `POST .../google/calendar/{calendar_id}/remove`: the agent stops using
/// the calendar (it stays in Google); logged as a security event because it
/// withdraws the agent's access (gcal-multi-calendar D7).
pub(crate) async fn calendar_remove(
    ws: Ws,
    Path((_, slug, calendar_id)): Path<(String, String, String)>,
) -> Response {
    let (google, spec) = match target(&ws, &slug).await {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    if !google.calendar_available() {
        return ws.not_found().await;
    }
    match google.calendar_remove(&spec, &calendar_id).await {
        Ok(()) => {
            ws.record(
                ws.event(SecurityEventKind::GoogleCalendarRemoved)
                    .detail(EventDetail {
                        google_service: Some(GoogleService::Calendar),
                        agent: Some(spec.id.to_string()),
                        ..EventDetail::default()
                    }),
            );
            back(
                &ws,
                &slug,
                Flash::success(Message::new("agents-google-flash-calendar-removed")),
            )
            .await
        }
        Err(e) => failed(&ws, &slug, e).await,
    }
}

/// `POST .../google/calendar/disconnect`.
pub(crate) async fn calendar_disconnect(
    ws: Ws,
    Path((_, slug)): Path<(String, String)>,
) -> Response {
    let (google, spec) = match target(&ws, &slug).await {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    if !google.calendar_available() {
        return ws.not_found().await;
    }
    match google.calendar_disconnect(&spec).await {
        Ok(had_credential) => {
            if had_credential {
                ws.record(google_event(&ws, GoogleService::Calendar, &spec));
            }
            back(
                &ws,
                &slug,
                Flash::success(Message::new("agents-google-flash-calendar-disconnected")),
            )
            .await
        }
        Err(e) => failed(&ws, &slug, e).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_query_falls_back_to_defaults() {
        assert_eq!(DriveListQuery::from_query(""), DriveListQuery::default());
        for raw in [
            "drive_kind=nope&drive_sort=random&drive_page=0",
            "drive_page=abc&drive_kind=&drive_sort=",
            "drive_page=-3",
            "google=drive-connected&q=x&page=4",
        ] {
            assert_eq!(
                DriveListQuery::from_query(raw),
                DriveListQuery::default(),
                "{raw}"
            );
        }
        let q = DriveListQuery::from_query(
            "drive_q=+%E5%A0%B1%E8%A1%A8+&drive_kind=folder&drive_sort=name_desc&drive_page=3&google=x",
        );
        assert_eq!(
            q,
            DriveListQuery {
                name: "報表".into(),
                kind: DriveKindFilter::Folder,
                sort: DriveSort::NameDesc,
                page: 3,
            }
        );
        assert!(q.filtered());
        let long = format!("drive_q={}", "a".repeat(150));
        assert_eq!(DriveListQuery::from_query(&long).name.chars().count(), 100);
        let spaces = format!("drive_q={}+b", "a".repeat(99));
        assert_eq!(DriveListQuery::from_query(&spaces).name, "a".repeat(99));
        // Order alone is not a filter.
        assert!(!DriveListQuery::from_query("drive_sort=name_asc").filtered());
    }

    #[test]
    fn list_query_urls_omit_defaults_and_round_trip() {
        let base = "/console/w/x/agents/a/google";
        assert_eq!(
            DriveListQuery::default().url(base, 1),
            format!("{base}#drive")
        );
        assert_eq!(
            DriveListQuery::default().url(base, 2),
            format!("{base}?drive_page=2#drive")
        );
        let q = DriveListQuery {
            name: "100%_done & 報表".into(),
            kind: DriveKindFilter::File,
            sort: DriveSort::AddedAsc,
            page: 1,
        };
        let url = q.url(base, 4);
        assert!(!url.contains(' ') && !url.contains("報"), "{url}");
        let raw = url
            .strip_prefix(&format!("{base}?"))
            .and_then(|r| r.strip_suffix("#drive"))
            .unwrap();
        assert_eq!(
            DriveListQuery::from_query(raw),
            DriveListQuery {
                page: 4,
                ..q.clone()
            }
        );
        assert_eq!(DriveListQuery::from_form(raw.as_bytes()).page, 4);
        assert_eq!(
            q.params(1),
            [
                (PARAM_Q, "100%_done & 報表".to_owned()),
                (PARAM_KIND, "file".to_owned()),
                (PARAM_SORT, "added_asc".to_owned()),
            ]
        );
    }

    fn file(id: &str, name: &str, folder: bool, day: u32) -> DriveFileView {
        DriveFileView {
            id: id.into(),
            name: name.into(),
            mime_type: if folder {
                DRIVE_FOLDER_MIME
            } else {
                "text/plain"
            }
            .into(),
            created_by_agent: false,
            link_shared: false,
            added_at: format!("2026-11-{day:02}T00:00:00Z").parse().unwrap(),
        }
    }

    fn ids(s: &DriveState) -> Vec<&str> {
        s.files.iter().map(|f| f.id.as_str()).collect()
    }

    #[test]
    fn apply_matches_the_connectors_semantics() {
        let all = vec![
            file("f1", "週報表.xlsx", false, 1),
            file("f2", "Monthly Report", false, 2),
            file("d1", "報表資料夾", true, 2),
            file("f3", "100%_done", false, 3),
            file("f4", "apple", false, 3),
        ];
        let q = |name: &str, kind, sort| DriveListQuery {
            name: name.into(),
            kind,
            sort,
            page: 1,
        };
        let all_kinds = DriveKindFilter::All;
        let s = q("", all_kinds, DriveSort::AddedDesc).apply(all.clone());
        assert_eq!(ids(&s), ["f4", "f3", "f2", "d1", "f1"]);
        assert_eq!((s.total, s.matched, s.page, s.pages), (5, 5, 1, 1));
        let s = q("REPORT", all_kinds, DriveSort::AddedAsc).apply(all.clone());
        assert_eq!(ids(&s), ["f2"]);
        assert_eq!((s.total, s.matched), (5, 1));
        assert_eq!(
            ids(&q("%_", all_kinds, DriveSort::AddedAsc).apply(all.clone())),
            ["f3"]
        );
        assert_eq!(
            ids(&q("報表", DriveKindFilter::File, DriveSort::AddedAsc).apply(all.clone())),
            ["f1"]
        );
        assert_eq!(
            ids(&q("", DriveKindFilter::Folder, DriveSort::AddedAsc).apply(all.clone())),
            ["d1"]
        );
        assert_eq!(
            ids(&q("", all_kinds, DriveSort::NameAsc).apply(all.clone())),
            // Code point order: 報 (U+5831) before 週 (U+9031).
            ["f3", "f4", "f2", "d1", "f1"]
        );
        assert_eq!(
            ids(&q("", all_kinds, DriveSort::NameDesc).apply(all.clone())),
            ["f1", "d1", "f2", "f4", "f3"]
        );
    }

    #[test]
    fn apply_pages_and_clamps() {
        let all: Vec<_> = (0..60)
            .map(|i| file(&format!("f{i:02}"), "x", false, 1))
            .collect();
        let page = |p| {
            DriveListQuery {
                page: p,
                ..DriveListQuery::default()
            }
            .apply(all.clone())
        };
        let first = page(1);
        assert_eq!((first.page, first.pages, first.files.len()), (1, 3, 25));
        assert_eq!(first.files[0].id, "f59");
        let last = page(3);
        assert_eq!(last.files.len(), 10);
        assert_eq!(last.files[9].id, "f00");
        assert_eq!(page(9).page, 3);
        assert_eq!(page(0).page, 1);
        let empty = DriveListQuery::default().apply(Vec::new());
        assert_eq!((empty.total, empty.page, empty.pages), (0, 1, 1));
    }

    #[test]
    fn names_and_ids_are_validated() {
        assert_eq!(clean_name("  團隊行程 "), Some("團隊行程".into()));
        let long = "x".repeat(MAX_CALENDAR_NAME + 1);
        for bad in ["", "   ", "a\nb", long.as_str()] {
            assert_eq!(clean_name(bad), None, "{bad:?}");
        }
        assert!(valid_file_id("1AbC-d_9"));
        let long = "x".repeat(257);
        for bad in ["", "a/b", "a b", "<x>", long.as_str()] {
            assert!(!valid_file_id(bad), "{bad:?}");
        }
    }
}
