//! The `gcal_*` platform tools (design D6, gcal-multi-calendar D3–D6).
//!
//! They run in the platform process (never in the agent's sandbox) and act
//! only on the calling agent's recorded calendars: a model-given
//! `calendar_id` is accepted only when it is in the agent's own
//! `agent_calendars` records, checked before any request is sent to Google.
//! Arguments are validated first, too. Failures are returned as `is_error`
//! tool results with safe messages; Google credentials, URLs and slash
//! commands never appear in them.

use std::sync::Arc;

use agents_core::AgentSpec;
use agents_core::connector::{GoogleSetting, console_setting_hint};
use agents_core::tool::{Tool, ToolCategory, ToolContext, ToolFatal, ToolOutput};
use agents_store::{AgentCalendar, AgentStore, MAX_AGENT_CALENDARS};
use async_trait::async_trait;
use chrono::Utc;
use chrono_tz::Tz;
use serde_json::{Value, json};
use tokio::task::JoinSet;

use crate::Inner;
use crate::calendar_api::ApiError;
use crate::calendars::{CoreError, check_calendar_name};
use crate::events::{self, ArgError};
use crate::settings::CONNECTOR_ID;
use crate::tokens::TokenError;

/// Tool names, in a stable order.
pub const TOOL_NAMES: [&str; 7] = [
    "gcal_list_events",
    "gcal_create_event",
    "gcal_update_event",
    "gcal_delete_event",
    "gcal_list_calendars",
    "gcal_create_calendar",
    "gcal_rename_calendar",
];

/// How many calendars `gcal_list_events` queries at once (D3).
const LIST_CONCURRENCY: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    List,
    Create,
    Update,
    Delete,
    ListCalendars,
    CreateCalendar,
    RenameCalendar,
}

/// All kinds, in [`TOOL_NAMES`] order.
const KINDS: [Kind; 7] = [
    Kind::List,
    Kind::Create,
    Kind::Update,
    Kind::Delete,
    Kind::ListCalendars,
    Kind::CreateCalendar,
    Kind::RenameCalendar,
];

struct GcalTool {
    inner: Arc<Inner>,
    kind: Kind,
    definition: Value,
}

pub(crate) fn tools(inner: Arc<Inner>) -> Vec<Arc<dyn Tool>> {
    KINDS
        .into_iter()
        .map(|kind| {
            Arc::new(GcalTool {
                inner: inner.clone(),
                kind,
                definition: definition(kind),
            }) as Arc<dyn Tool>
        })
        .collect()
}

const TIME_HELP: &str = "RFC 3339 with offset (e.g. 2026-11-06T15:00:00+08:00) or local \
    YYYY-MM-DDTHH:MM[:SS] in time_zone; with all_day=true a date YYYY-MM-DD";

/// When to make a new calendar (D3): only in the tool descriptions.
const NEW_CALENDAR_POLICY: &str = "Prefer the default calendar: only create a new calendar \
    when the user explicitly asks for one or the events really need a separate category.";

fn reminders_schema() -> Value {
    json!({
        "type": "array",
        "maxItems": events::MAX_REMINDERS,
        "description": "Reminder overrides (replace the calendar's default reminders). Google \
            notifies the user this many minutes before the start. An empty list means no reminders.",
        "items": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "method": {"type": "string", "enum": ["popup", "email"]},
                "minutes": {"type": "integer", "minimum": 0, "maximum": events::MAX_REMINDER_MINUTES}
            },
            "required": ["method", "minutes"]
        }
    })
}

fn calendar_id_schema(description: &str) -> Value {
    json!({"type": "string", "description": description})
}

fn event_properties() -> serde_json::Map<String, Value> {
    let props = json!({
        "summary": {"type": "string", "description": "Event title."},
        "start": {"type": "string", "description": format!("Start time: {TIME_HELP}.")},
        "end": {"type": "string", "description": format!(
            "End time, after start: {TIME_HELP}. For all-day events end is exclusive \
             (a one-day event on 2026-11-06 ends 2026-11-07).")},
        "time_zone": {"type": "string", "description": "IANA time zone of start/end, e.g. \
            Asia/Taipei. Defaults to the calendar's time zone; always set it (or use offsets) \
            when the user means a specific local time."},
        "all_day": {"type": "boolean", "description": "All-day event (start/end are dates)."},
        "description": {"type": "string"},
        "location": {"type": "string"},
        "recurrence": {
            "type": "array",
            "maxItems": events::MAX_RECURRENCE_LINES,
            "items": {"type": "string"},
            "description": "RFC 5545 lines, each starting with RRULE:, EXDATE: or RDATE: \
                (e.g. RRULE:FREQ=MONTHLY;BYMONTHDAY=5)."
        },
        "reminders": reminders_schema()
    });
    match props {
        Value::Object(m) => m,
        _ => unreachable!(),
    }
}

fn definition(kind: Kind) -> Value {
    let (name, description, schema) = match kind {
        Kind::List => (
            TOOL_NAMES[0],
            "List events on this agent's Google calendars, ordered by start time (recurring \
             events are expanded). Without calendar_id all of the agent's calendars are \
             searched. Defaults to the next 7 days. Returns each event's id, calendar_id and \
             calendar_name, title, start/end with time zone, all-day flag, recurrence and \
             reminders."
                .to_owned(),
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "calendar_id": calendar_id_schema("Only list this calendar (an id from \
                        gcal_list_calendars). Omit to list all of the agent's calendars."),
                    "time_min": {"type": "string", "description": "Earliest end time to include: \
                        RFC 3339, YYYY-MM-DDTHH:MM[:SS] or YYYY-MM-DD in the calendar's time zone. \
                        Default: now."},
                    "time_max": {"type": "string", "description": "Latest start time to include \
                        (same formats). Default: 7 days after time_min."},
                    "query": {"type": "string", "description": "Free-text search in event fields."},
                    "max_results": {"type": "integer", "minimum": 1,
                        "maximum": events::MAX_LIST_RESULTS, "description": "Default 50."}
                }
            }),
        ),
        Kind::Create => {
            let mut props = event_properties();
            props.insert(
                "calendar_id".into(),
                calendar_id_schema(
                    "Calendar to create the event on (an id from gcal_list_calendars). Omit to \
                     use the default calendar.",
                ),
            );
            (
                TOOL_NAMES[1],
                "Create an event on one of this agent's Google calendars (the default calendar \
                 unless calendar_id is given; if the agent has no calendar yet, a default \
                 calendar is created first). Use reminders (popup or email, minutes before \
                 start) so Google notifies the user. Nobody is invited and no notification \
                 emails are sent."
                    .to_owned(),
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "properties": props,
                    "required": ["summary", "start", "end"]
                }),
            )
        }
        Kind::Update => {
            let mut props = event_properties();
            props.insert(
                "event_id".into(),
                json!({"type": "string", "description": "Id of the event to change."}),
            );
            props.insert(
                "calendar_id".into(),
                calendar_id_schema(
                    "Calendar the event is on (its calendar_id from gcal_list_events). Omit to \
                     search the agent's calendars.",
                ),
            );
            (
                TOOL_NAMES[2],
                "Change an event on one of this agent's Google calendars. Only the given \
                 fields change. To change the time give both start and end. reminders and \
                 recurrence replace the existing lists."
                    .to_owned(),
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "properties": props,
                    "required": ["event_id"]
                }),
            )
        }
        Kind::Delete => (
            TOOL_NAMES[3],
            "Delete an event from one of this agent's Google calendars.".to_owned(),
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "event_id": {"type": "string", "description": "Id of the event to delete."},
                    "calendar_id": calendar_id_schema("Calendar the event is on (its calendar_id \
                        from gcal_list_events). Omit to search the agent's calendars.")
                },
                "required": ["event_id"]
            }),
        ),
        Kind::ListCalendars => (
            TOOL_NAMES[4],
            "List this agent's Google calendars: each calendar's calendar_id, name and whether \
             it is the default calendar (used when no calendar_id is given)."
                .to_owned(),
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {}
            }),
        ),
        Kind::CreateCalendar => (
            TOOL_NAMES[5],
            format!(
                "Create a new Google calendar for this agent in the user's Google Calendar and \
                 return its calendar_id. {NEW_CALENDAR_POLICY} The agent's first calendar \
                 becomes its default. At most {MAX_AGENT_CALENDARS} calendars; names must be \
                 unique among the agent's calendars."
            ),
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "name": {"type": "string", "description": format!(
                        "Calendar name (at most {} characters).",
                        crate::calendars::MAX_SUMMARY_CHARS
                    )}
                },
                "required": ["name"]
            }),
        ),
        Kind::RenameCalendar => (
            TOOL_NAMES[6],
            "Rename one of this agent's Google calendars (also in the user's Google Calendar). \
             Names must be unique among the agent's calendars."
                .to_owned(),
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "calendar_id": calendar_id_schema("The calendar to rename (an id from \
                        gcal_list_calendars)."),
                    "name": {"type": "string", "description": format!(
                        "New name (at most {} characters).",
                        crate::calendars::MAX_SUMMARY_CHARS
                    )}
                },
                "required": ["calendar_id", "name"]
            }),
        ),
    };
    json!({ "name": name, "description": description, "input_schema": schema })
}

/// A validated call: everything the model provided, checked before any
/// request is sent.
enum Call {
    List(Option<String>, events::ListQuery),
    Create(Option<String>, Value),
    Update(Option<String>, String, Value),
    Delete(Option<String>, String),
    ListCalendars,
    CreateCalendar(String),
    RenameCalendar(String, String),
}

/// Why a call failed; rendered by [`CallError::message`].
#[derive(Debug)]
enum CallError {
    InvalidArguments(String),
    NotEnabled,
    AgentGone,
    Token(TokenError),
    /// The model named a calendar id that is not recorded for this agent.
    CalendarNotFound(String),
    /// The calendar is gone at Google; its record was removed (D6).
    CalendarGone(AgentCalendar),
    LimitReached,
    /// Another calendar of the agent has this name (its id).
    DuplicateName(String),
    EventNotFound(String),
    Api(ApiError),
    Internal(String),
}

impl From<ArgError> for CallError {
    fn from(e: ArgError) -> Self {
        Self::InvalidArguments(e.0)
    }
}

impl From<TokenError> for CallError {
    fn from(e: TokenError) -> Self {
        Self::Token(e)
    }
}

impl CallError {
    /// `e` of an operation on the calendar `calendar_id`.
    fn from_core(e: CoreError, calendar_id: &str) -> Self {
        match e {
            CoreError::Token(t) => Self::Token(t),
            CoreError::Api(a) => Self::Api(a),
            CoreError::NotRecorded => Self::CalendarNotFound(calendar_id.to_owned()),
            CoreError::LimitReached => Self::LimitReached,
            CoreError::DuplicateName { calendar_id } => Self::DuplicateName(calendar_id),
            CoreError::Gone(c) => Self::CalendarGone(c),
            CoreError::Store(e) => store_error(e),
        }
    }

    /// The model-facing text; authorization errors say how to fix them in
    /// the console for the agent named `agent_name` (connectors-to-console
    /// D7), never with a URL or a slash command. A calendar that is gone
    /// never asks to reconnect (gcal-multi-calendar D6).
    fn message(&self, agent_name: &str) -> String {
        let connect = || console_setting_hint(agent_name, GoogleSetting::ConnectCalendar);
        let reconnect = || console_setting_hint(agent_name, GoogleSetting::ReconnectCalendar);
        match self {
            Self::InvalidArguments(m) => format!("invalid arguments: {m}"),
            Self::NotEnabled => format!(
                "Google Calendar is not available: it is not enabled for this agent; {}",
                connect()
            ),
            Self::AgentGone => {
                "Google Calendar is not available: this agent no longer exists".to_owned()
            }
            Self::Token(TokenError::NotConnected) => format!(
                "Google Calendar needs authorization: it is not connected for this agent yet; {}",
                connect()
            ),
            Self::Token(TokenError::Reauthorize) => format!(
                "Google Calendar needs to be reauthorized: the authorization was revoked or has \
                 expired; {}",
                reconnect()
            ),
            Self::Token(TokenError::Other(m)) => format!("Google Calendar is not available: {m}"),
            Self::CalendarNotFound(id) => format!(
                "calendar not found: `{}` is not one of this agent's calendars (list them with \
                 gcal_list_calendars to get valid calendar ids)",
                shorten(id).escape_debug()
            ),
            Self::CalendarGone(c) => {
                let mut m = format!(
                    "the calendar \"{}\" (calendar_id `{}`) no longer exists in Google Calendar or \
                     is no longer accessible, so it was removed from this agent's calendars; \
                     nothing was changed",
                    c.summary, c.calendar_id
                );
                if c.is_default {
                    m.push_str(
                        ". It was the default calendar: the next event created without \
                         calendar_id goes to the new default calendar, which is created \
                         automatically if the agent has no calendar left",
                    );
                }
                m
            }
            Self::LimitReached => format!(
                "calendar limit reached: this agent already has {MAX_AGENT_CALENDARS} calendars; \
                 use one of them (see gcal_list_calendars)"
            ),
            Self::DuplicateName(id) => format!(
                "this agent already has a calendar with this name (calendar_id `{id}`); use \
                 that calendar or choose another name"
            ),
            Self::EventNotFound(id) => format!(
                "event not found: `{id}` is not an event on this agent's calendars (list events \
                 with gcal_list_events to get valid ids)"
            ),
            Self::Api(ApiError::BadRequest(m)) => {
                format!("invalid arguments: Google rejected the request: {m}")
            }
            Self::Api(e) if e.is_rate_limited() => {
                "Google Calendar is temporarily limiting requests (rate limit); wait a moment \
                 and try again"
                    .to_owned()
            }
            Self::Api(e) => e.to_string(),
            Self::Internal(m) => m.clone(),
        }
    }
}

/// At most 100 characters of a model-given string, for error messages.
fn shorten(s: &str) -> String {
    s.chars().take(100).collect()
}

/// Cut `text` to at most `max` bytes on a char boundary and say so.
fn truncate(text: String, max: usize) -> String {
    if text.len() <= max {
        return text;
    }
    let note = format!("\n[truncated: output exceeded {max} bytes]");
    let keep = max.saturating_sub(note.len());
    let mut end = keep.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{note}", &text[..end])
}

fn store_error(e: agents_store::StoreError) -> CallError {
    tracing::error!(error = %e, "gcal store error");
    CallError::Internal("internal error while reading this agent's Calendar settings".into())
}

fn calendar_json(c: &AgentCalendar) -> Value {
    json!({ "calendar_id": c.calendar_id, "name": c.summary, "is_default": c.is_default })
}

/// `removed_calendars` entries (D6).
fn removed_json(removed: &[AgentCalendar]) -> Value {
    json!(
        removed
            .iter()
            .map(|c| json!({ "calendar_id": c.calendar_id, "name": c.summary }))
            .collect::<Vec<_>>()
    )
}

const REMOVED_NOTE: &str = "the calendars in removed_calendars no longer exist in Google \
    Calendar or are no longer accessible, so they were removed from this agent's calendars";

/// What an event operation on one calendar returned.
enum Searched<T> {
    Done(T, AgentCalendar),
    /// 404 on every calendar searched.
    NotFound,
}

impl GcalTool {
    fn default_zone(&self) -> Tz {
        self.inner
            .settings
            .default_time_zone
            .parse()
            .unwrap_or(chrono_tz::UTC)
    }

    fn validate(&self, input: Value) -> Result<Call, ArgError> {
        let tz = self.default_zone();
        Ok(match self.kind {
            Kind::List => {
                let mut a: events::ListArgs = events::parse(input)?;
                let cal = events::calendar_id(a.calendar_id.take().as_deref())?;
                Call::List(cal, events::list_query(a, tz, Utc::now())?)
            }
            Kind::Create => {
                let mut a: events::CreateArgs = events::parse(input)?;
                let cal = events::calendar_id(a.calendar_id.take().as_deref())?;
                Call::Create(cal, events::create_body(a, tz)?)
            }
            Kind::Update => {
                let mut a: events::UpdateArgs = events::parse(input)?;
                let cal = events::calendar_id(a.calendar_id.take().as_deref())?;
                let (id, patch) = events::update_patch(a, tz)?;
                Call::Update(cal, id, patch)
            }
            Kind::Delete => {
                let a: events::DeleteArgs = events::parse(input)?;
                let cal = events::calendar_id(a.calendar_id.as_deref())?;
                Call::Delete(cal, events::event_id(&a.event_id)?)
            }
            Kind::ListCalendars => {
                let _: events::NoArgs = events::parse(input)?;
                Call::ListCalendars
            }
            Kind::CreateCalendar => {
                let a: events::CreateCalendarArgs = events::parse(input)?;
                Call::CreateCalendar(
                    check_calendar_name(&a.name).map_err(|e| ArgError(e.reason()))?,
                )
            }
            Kind::RenameCalendar => {
                let a: events::RenameCalendarArgs = events::parse(input)?;
                let Some(cal) = events::calendar_id(Some(&a.calendar_id))? else {
                    return Err(ArgError("calendar_id must not be empty".into()));
                };
                let name = check_calendar_name(&a.name).map_err(|e| ArgError(e.reason()))?;
                Call::RenameCalendar(cal, name)
            }
        })
    }

    /// Connector enabled → agent exists in its tenant → credential stored.
    async fn ensure_connected(&self, agent: &AgentSpec) -> Result<AgentStore, CallError> {
        if !agent.has_connector(CONNECTOR_ID) {
            return Err(CallError::NotEnabled);
        }
        let store = self
            .inner
            .agent_store(agent.tenant_id, agent.key)
            .await
            .map_err(store_error)?
            .ok_or(CallError::AgentGone)?;
        if !store.has_calendar_credential().await.map_err(store_error)? {
            return Err(TokenError::NotConnected.into());
        }
        Ok(store)
    }

    /// The whitelist check (D3): `calendar_id` must be one of the agent's
    /// recorded calendars. Runs before any Google request.
    async fn recorded(
        &self,
        store: &AgentStore,
        calendar_id: &str,
    ) -> Result<AgentCalendar, CallError> {
        store
            .agent_calendar(calendar_id)
            .await
            .map_err(store_error)?
            .ok_or_else(|| CallError::CalendarNotFound(calendar_id.to_owned()))
    }

    /// `err` of an operation on `calendar`: a confirmed-gone calendar is
    /// forgotten and reported as such (D6).
    async fn explain(
        &self,
        store: &AgentStore,
        calendar: &AgentCalendar,
        err: CoreError,
    ) -> CallError {
        CallError::from_core(
            self.inner.gone_or(store, calendar, err).await,
            &calendar.calendar_id,
        )
    }

    async fn run(&self, agent: &AgentSpec, input: Value) -> Result<String, CallError> {
        // Validate first: invalid input never reaches Google, and never
        // creates a calendar.
        let call = self.validate(input)?;
        let store = self.ensure_connected(agent).await?;
        match call {
            Call::List(cal, q) => self.list_events(&store, cal, q).await,
            Call::Create(cal, body) => self.create_event(&store, cal, body).await,
            Call::Update(cal, id, patch) => {
                let api = &self.inner.api;
                let (eid, patch) = (id.as_str(), &patch);
                let zone = self.inner.settings.default_time_zone.as_str();
                let (found, removed) = self
                    .search(&store, cal, eid, |t, c| async move {
                        api.patch_event(&t, &c, eid, patch).await
                    })
                    .await?;
                match found {
                    Searched::Done(ev, c) => {
                        let mut out = json!({
                            "updated": events::event_view(&ev, zone, &c.calendar_id, &c.summary)
                        });
                        add_removed(&mut out, &removed);
                        Ok(out.to_string())
                    }
                    Searched::NotFound => Err(CallError::EventNotFound(eid.to_owned())),
                }
            }
            Call::Delete(cal, id) => {
                let api = &self.inner.api;
                let eid = id.as_str();
                let (found, removed) = self
                    .search(&store, cal, eid, |t, c| async move {
                        api.delete_event(&t, &c, eid).await
                    })
                    .await?;
                match found {
                    Searched::Done((), c) => {
                        let mut out = json!({
                            "deleted": eid,
                            "calendar_id": c.calendar_id,
                            "calendar_name": c.summary,
                        });
                        add_removed(&mut out, &removed);
                        Ok(out.to_string())
                    }
                    Searched::NotFound => Err(CallError::EventNotFound(eid.to_owned())),
                }
            }
            Call::ListCalendars => {
                let calendars = store.agent_calendars().await.map_err(store_error)?;
                let mut out = json!({
                    "count": calendars.len(),
                    "max_calendars": MAX_AGENT_CALENDARS,
                    "calendars": calendars.iter().map(calendar_json).collect::<Vec<_>>(),
                });
                if calendars.is_empty() {
                    out["note"] = json!(
                        "this agent has no calendars yet; creating an event without calendar_id \
                         creates the default calendar automatically"
                    );
                }
                Ok(out.to_string())
            }
            Call::CreateCalendar(name) => {
                let created = self
                    .inner
                    .create_calendar(&store, &name)
                    .await
                    .map_err(|e| CallError::from_core(e, ""))?;
                Ok(json!({ "created": calendar_json(&created) }).to_string())
            }
            Call::RenameCalendar(cal, name) => {
                self.recorded(&store, &cal).await?;
                let summary = self
                    .inner
                    .rename_calendar(&store, &cal, &name)
                    .await
                    .map_err(|e| CallError::from_core(e, &cal))?;
                Ok(json!({ "renamed": { "calendar_id": cal, "name": summary } }).to_string())
            }
        }
    }

    /// `gcal_create_event`: on the named calendar, or on the default one,
    /// created first when the agent has none (D4) — only after the arguments
    /// and the credential were checked.
    async fn create_event(
        &self,
        store: &AgentStore,
        cal: Option<String>,
        body: Value,
    ) -> Result<String, CallError> {
        let calendar = match cal {
            Some(id) => self.recorded(store, &id).await?,
            None => self
                .inner
                .ensure_default_calendar(store)
                .await
                .map_err(|e| CallError::from_core(e, ""))?,
        };
        let api = &self.inner.api;
        let zone = self.inner.settings.default_time_zone.as_str();
        let (id, body) = (calendar.calendar_id.as_str(), &body);
        match self
            .inner
            .with_token(
                store,
                |t| async move { api.insert_event(&t, id, body).await },
            )
            .await
        {
            Ok(ev) => Ok(json!({
                "created": events::event_view(&ev, zone, &calendar.calendar_id, &calendar.summary)
            })
            .to_string()),
            Err(e) => Err(self.explain(store, &calendar, e).await),
        }
    }

    /// `gcal_list_events`: one calendar, or all of the agent's calendars
    /// ([`LIST_CONCURRENCY`] at a time) merged by start time (D3). Gone
    /// calendars are forgotten and listed in `removed_calendars` (D6). No
    /// calendar is ever created here.
    async fn list_events(
        &self,
        store: &AgentStore,
        cal: Option<String>,
        q: events::ListQuery,
    ) -> Result<String, CallError> {
        let single = cal.is_some();
        let calendars = match cal {
            Some(id) => vec![self.recorded(store, &id).await?],
            None => store.agent_calendars().await.map_err(store_error)?,
        };
        let mut out = json!({
            "time_min": q.time_min,
            "time_max": q.time_max,
            "time_zone": q.time_zone,
        });
        if calendars.is_empty() {
            out["count"] = json!(0);
            out["events"] = json!([]);
            out["note"] = json!(
                "this agent has no calendars yet, so there are no events; creating an event \
                 without calendar_id creates the default calendar automatically"
            );
            return Ok(out.to_string());
        }
        let results = self.fetch_lists(store, &calendars, &q).await?;
        let zone: Tz = q.time_zone.parse().unwrap_or(chrono_tz::UTC);
        let mut items: Vec<Value> = Vec::new();
        let mut more = false;
        let mut removed: Vec<AgentCalendar> = Vec::new();
        for (calendar, res) in calendars.iter().zip(results) {
            let v = match res {
                Ok(v) => v,
                Err(e) => match self.explain(store, calendar, e).await {
                    CallError::CalendarGone(c) if !single => {
                        removed.push(c);
                        continue;
                    }
                    other => return Err(other),
                },
            };
            let list_zone = v["timeZone"].as_str().unwrap_or(&q.time_zone);
            if single && let Some(z) = v["timeZone"].as_str() {
                out["time_zone"] = json!(z);
            }
            if let Some(a) = v["items"].as_array() {
                items.extend(a.iter().map(|e| {
                    events::event_view(e, list_zone, &calendar.calendar_id, &calendar.summary)
                }));
            }
            more |= v.get("nextPageToken").is_some();
        }
        // Stable: equal starts keep the calendars' order.
        items.sort_by_key(|e| {
            events::view_start(e, zone).unwrap_or(chrono::DateTime::<Utc>::MAX_UTC)
        });
        let max = q.max_results as usize;
        if items.len() > max {
            items.truncate(max);
            more = true;
        }
        out["count"] = json!(items.len());
        out["events"] = json!(items);
        if more {
            out["more_events"] = json!(true);
        }
        add_removed(&mut out, &removed);
        Ok(out.to_string())
    }

    /// `events.list` on each of `calendars`, at most [`LIST_CONCURRENCY`]
    /// at once; results in the order of `calendars`.
    async fn fetch_lists(
        &self,
        store: &AgentStore,
        calendars: &[AgentCalendar],
        q: &events::ListQuery,
    ) -> Result<Vec<Result<Value, CoreError>>, CallError> {
        let params = Arc::new(q.params());
        let mut results: Vec<Option<Result<Value, CoreError>>> =
            calendars.iter().map(|_| None).collect();
        let mut set = JoinSet::new();
        let mut next = 0;
        while next < calendars.len() || !set.is_empty() {
            while next < calendars.len() && set.len() < LIST_CONCURRENCY {
                let (inner, store, params) = (self.inner.clone(), store.clone(), params.clone());
                let id = calendars[next].calendar_id.clone();
                let i = next;
                set.spawn(async move {
                    let pairs: Vec<(&str, &str)> =
                        params.iter().map(|(k, v)| (*k, v.as_str())).collect();
                    let (api, pairs, id) = (&inner.api, &pairs, id.as_str());
                    let res = inner
                        .with_token(
                            &store,
                            |t| async move { api.list_events(&t, id, pairs).await },
                        )
                        .await;
                    (i, res)
                });
                next += 1;
            }
            if let Some(joined) = set.join_next().await {
                let (i, res) = joined.map_err(|e| {
                    tracing::error!(error = %e, "gcal list task failed");
                    CallError::Internal("internal error while listing events".into())
                })?;
                results[i] = Some(res);
            }
        }
        Ok(results
            .into_iter()
            .map(|r| r.unwrap_or_else(|| Err(CoreError::Api(ApiError::Other("missing".into())))))
            .collect())
    }

    /// Run an event operation `op(token, calendar_id)` on the named
    /// calendar, or (D5) on the agent's calendars in turn — the default
    /// first, then oldest first — moving on after a 404. Also returns the
    /// calendars found gone (and forgotten) on the way.
    async fn search<T, F, Fut>(
        &self,
        store: &AgentStore,
        cal: Option<String>,
        event_id: &str,
        op: F,
    ) -> Result<(Searched<T>, Vec<AgentCalendar>), CallError>
    where
        F: Fn(agents_store::SecretString, String) -> Fut,
        Fut: std::future::Future<Output = Result<T, ApiError>>,
    {
        if let Some(id) = cal {
            let calendar = self.recorded(store, &id).await?;
            let res = self
                .inner
                .with_token(store, |t| op(t, calendar.calendar_id.clone()))
                .await;
            return match res {
                Ok(v) => Ok((Searched::Done(v, calendar), Vec::new())),
                Err(e) => match self.explain(store, &calendar, e).await {
                    CallError::Api(ApiError::NotFound) => {
                        Err(CallError::EventNotFound(event_id.to_owned()))
                    }
                    other => Err(other),
                },
            };
        }
        let mut calendars = store.agent_calendars().await.map_err(store_error)?;
        // Default first; the rest stay oldest first.
        calendars.sort_by_key(|c| !c.is_default);
        let mut removed = Vec::new();
        for calendar in calendars {
            let res = self
                .inner
                .with_token(store, |t| op(t, calendar.calendar_id.clone()))
                .await;
            match res {
                Ok(v) => return Ok((Searched::Done(v, calendar), removed)),
                // Not on this calendar: try the next one.
                Err(CoreError::Api(ApiError::NotFound)) => {}
                Err(e) => match self.explain(store, &calendar, e).await {
                    CallError::CalendarGone(c) => removed.push(c),
                    other => return Err(other),
                },
            }
        }
        Ok((Searched::NotFound, removed))
    }
}

fn add_removed(out: &mut Value, removed: &[AgentCalendar]) {
    if !removed.is_empty() {
        out["removed_calendars"] = removed_json(removed);
        out["removed_note"] = json!(REMOVED_NOTE);
    }
}

#[async_trait]
impl Tool for GcalTool {
    fn category(&self) -> ToolCategory {
        ToolCategory::GoogleCalendar
    }

    fn name(&self) -> &str {
        self.definition["name"].as_str().unwrap_or_default()
    }

    fn definition(&self) -> Value {
        self.definition.clone()
    }

    fn uses_sandbox(&self) -> bool {
        false
    }

    async fn call(&self, ctx: &ToolContext<'_>, input: Value) -> Result<ToolOutput, ToolFatal> {
        let out = match self.run(ctx.agent, input).await {
            Ok(text) => ToolOutput::ok(truncate(text, ctx.max_result_bytes)),
            Err(e) => {
                let name = if ctx.agent.name.trim().is_empty() {
                    ctx.agent.id.as_str()
                } else {
                    ctx.agent.name.as_str()
                };
                ToolOutput::error(truncate(e.message(name), ctx.max_result_bytes))
            }
        };
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_respects_char_boundaries_and_cap() {
        let s = "日".repeat(100);
        let t = truncate(s, 80);
        assert!(t.len() <= 80);
        assert!(t.contains("[truncated"));
        assert_eq!(truncate("short".into(), 80), "short");
    }

    #[test]
    fn schemas_have_no_attendee_conference_or_delete_calendar_fields() {
        for kind in KINDS {
            let d = definition(kind);
            let schema = &d["input_schema"];
            assert_eq!(schema["additionalProperties"], false, "{d}");
            let props = schema["properties"].as_object().unwrap();
            for k in props.keys() {
                let lk = k.to_lowercase();
                assert!(
                    !lk.contains("attendee") && !lk.contains("conference"),
                    "{k}"
                );
                // The only calendar field is the whitelisted calendar_id.
                assert!(!lk.contains("calendar") || k == "calendar_id", "{k}");
            }
            let text = d.to_string();
            assert!(!text.contains("http") && !text.contains("/calendar"), "{d}");
        }
        let names: Vec<String> = KINDS
            .into_iter()
            .map(|k| definition(k)["name"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(names, TOOL_NAMES);
        // Agents can never delete or remove a calendar.
        assert!(
            TOOL_NAMES.iter().all(
                |n| !(n.contains("calendar") && (n.contains("delete") || n.contains("remove")))
            )
        );
        // Event tools take an optional calendar_id.
        for kind in [Kind::List, Kind::Create, Kind::Update, Kind::Delete] {
            let d = definition(kind);
            assert!(d["input_schema"]["properties"]["calendar_id"].is_object());
            let required = d["input_schema"]["required"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            assert!(!required.contains(&json!("calendar_id")), "{d}");
        }
        // The new-calendar policy is in the create_calendar description.
        let create = definition(Kind::CreateCalendar);
        assert!(
            create["description"]
                .as_str()
                .unwrap()
                .contains(NEW_CALENDAR_POLICY)
        );
    }

    fn gone(is_default: bool) -> CallError {
        CallError::CalendarGone(AgentCalendar {
            calendar_id: "c1@group.calendar.google.com".into(),
            summary: "專案 X".into(),
            is_default,
        })
    }

    #[test]
    fn error_messages_point_to_the_console_search() {
        for e in [
            CallError::NotEnabled,
            CallError::Token(TokenError::NotConnected),
            CallError::Token(TokenError::Reauthorize),
        ] {
            let m = e.message("行銷助理");
            assert!(m.contains("\"行銷助理 Google services\""), "{e:?}: {m}");
            assert!(m.contains("Google Calendar"), "{e:?}: {m}");
            assert!(
                !m.contains("/calendar") && !m.contains("http"),
                "{e:?}: {m}"
            );
        }
        assert!(
            CallError::Token(TokenError::NotConnected)
                .message("A")
                .contains("authorization")
        );
        assert!(
            CallError::Token(TokenError::Reauthorize)
                .message("A")
                .contains("reauthorized")
        );
        assert!(
            CallError::EventNotFound("x".into())
                .message("A")
                .starts_with("event not found")
        );
    }

    #[test]
    fn calendar_errors_never_ask_to_reconnect() {
        let rate_limited = CallError::Api(ApiError::Forbidden {
            message: "Rate Limit Exceeded".into(),
            reason: Some("rateLimitExceeded".into()),
        });
        for e in [
            gone(false),
            gone(true),
            CallError::CalendarNotFound("someone@example.com".into()),
            CallError::LimitReached,
            CallError::DuplicateName("c2@group.calendar.google.com".into()),
            rate_limited,
        ] {
            let m = e.message("行銷助理");
            assert!(!m.contains("Google services"), "{e:?}: {m}");
            assert!(
                !m.contains("reconnect") && !m.contains("authoriz"),
                "{e:?}: {m}"
            );
            assert!(
                !m.contains("/calendar") && !m.contains("http"),
                "{e:?}: {m}"
            );
        }
        let m = gone(false).message("A");
        assert!(
            m.contains("no longer exists") && m.contains("removed"),
            "{m}"
        );
        assert!(m.contains("專案 X"), "{m}");
        assert!(gone(true).message("A").contains("default calendar"));
        assert!(
            CallError::CalendarNotFound("x".into())
                .message("A")
                .starts_with("calendar not found")
        );
        let long = "x".repeat(5000);
        assert!(CallError::CalendarNotFound(long).message("A").len() < 400);
    }
}
