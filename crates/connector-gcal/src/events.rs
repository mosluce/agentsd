//! Arguments of the `gcal_*` tools (design D6): strict parsing and
//! validation, the Google request bodies built from them, and the compact
//! event view returned to the model.
//!
//! Everything here is pure (no I/O): invalid input is rejected before any
//! request is sent to Google. The schemas deliberately have **no** attendee
//! or conference fields and reject unknown fields, so the model never invites
//! anyone. The optional `calendar_id` is only syntax-checked here; the tools
//! accept it only when it is one of the agent's recorded calendars
//! (gcal-multi-calendar D3).

use chrono::{
    DateTime, Duration, FixedOffset, LocalResult, NaiveDate, NaiveDateTime, TimeZone, Utc,
};
use chrono_tz::Tz;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

/// Default and maximum number of events `gcal_list_events` returns.
pub(crate) const MAX_LIST_RESULTS: u32 = 50;
/// Default `gcal_list_events` window when `time_max` is not given.
pub(crate) const DEFAULT_LIST_DAYS: i64 = 7;
/// At most this many reminder overrides per event (Google's own limit).
pub(crate) const MAX_REMINDERS: usize = 5;
/// Reminder lead times are at most four weeks (Google's own limit).
pub(crate) const MAX_REMINDER_MINUTES: u32 = 40_320;
/// At most this many recurrence lines.
pub(crate) const MAX_RECURRENCE_LINES: usize = 20;
const MAX_SUMMARY_CHARS: usize = 1_024;
const MAX_LOCATION_CHARS: usize = 1_024;
const MAX_DESCRIPTION_CHARS: usize = 8_192;
const MAX_QUERY_CHARS: usize = 500;
const MAX_EVENT_ID_CHARS: usize = 1_024;
const MAX_CALENDAR_ID_CHARS: usize = 1_024;
const RECURRENCE_PREFIXES: [&str; 3] = ["RRULE:", "EXDATE:", "RDATE:"];

/// An argument error, shown to the model as `invalid arguments: …`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub(crate) struct ArgError(pub String);

fn err<T>(msg: impl Into<String>) -> Result<T, ArgError> {
    Err(ArgError(msg.into()))
}

/// Deserialize tool input strictly (unknown fields are errors).
pub(crate) fn parse<T: DeserializeOwned>(input: Value) -> Result<T, ArgError> {
    let input = if input.is_null() { json!({}) } else { input };
    serde_json::from_value(input).map_err(|e| ArgError(e.to_string()))
}

// ---------------------------------------------------------------------------
// Raw (deserialized) arguments
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListArgs {
    pub calendar_id: Option<String>,
    pub time_min: Option<String>,
    pub time_max: Option<String>,
    pub query: Option<String>,
    pub max_results: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ReminderMethod {
    Popup,
    Email,
}

impl ReminderMethod {
    fn as_str(self) -> &'static str {
        match self {
            Self::Popup => "popup",
            Self::Email => "email",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Reminder {
    pub method: ReminderMethod,
    pub minutes: u32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateArgs {
    pub calendar_id: Option<String>,
    pub summary: String,
    pub start: String,
    pub end: String,
    pub time_zone: Option<String>,
    pub all_day: Option<bool>,
    pub description: Option<String>,
    pub location: Option<String>,
    pub recurrence: Option<Vec<String>>,
    pub reminders: Option<Vec<Reminder>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateArgs {
    pub calendar_id: Option<String>,
    pub event_id: String,
    pub summary: Option<String>,
    pub start: Option<String>,
    pub end: Option<String>,
    pub time_zone: Option<String>,
    pub all_day: Option<bool>,
    pub description: Option<String>,
    pub location: Option<String>,
    pub recurrence: Option<Vec<String>>,
    pub reminders: Option<Vec<Reminder>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeleteArgs {
    pub calendar_id: Option<String>,
    pub event_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateCalendarArgs {
    pub name: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RenameCalendarArgs {
    pub calendar_id: String,
    pub name: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NoArgs {}

// ---------------------------------------------------------------------------
// Validated requests
// ---------------------------------------------------------------------------

/// A validated `events.list` query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ListQuery {
    pub time_min: String,
    pub time_max: String,
    pub query: Option<String>,
    pub max_results: u32,
    /// Zone Google renders event times in (the calendar's default zone).
    pub time_zone: String,
}

impl ListQuery {
    /// Query parameters for `events.list`.
    pub(crate) fn params(&self) -> Vec<(&'static str, String)> {
        let mut p = vec![
            ("timeMin", self.time_min.clone()),
            ("timeMax", self.time_max.clone()),
            ("singleEvents", "true".to_owned()),
            ("orderBy", "startTime".to_owned()),
            ("maxResults", self.max_results.to_string()),
            ("timeZone", self.time_zone.clone()),
        ];
        if let Some(q) = &self.query {
            p.push(("q", q.clone()));
        }
        p
    }
}

/// Parse an IANA zone name.
pub(crate) fn parse_zone(name: &str) -> Result<Tz, ArgError> {
    name.trim().parse::<Tz>().map_err(|_| {
        ArgError(format!(
            "time_zone `{name}` is not a valid IANA time zone (e.g. `Asia/Taipei`, `Europe/Berlin`, `UTC`)"
        ))
    })
}

fn parse_date(field: &str, s: &str) -> Result<NaiveDate, ArgError> {
    NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d").map_err(|_| {
        ArgError(format!(
            "{field} `{s}` is not a valid date; all-day events take `YYYY-MM-DD`"
        ))
    })
}

fn parse_local(s: &str) -> Option<NaiveDateTime> {
    let s = s.trim();
    NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S")
        .or_else(|_| NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M"))
        .ok()
}

fn resolve_local(
    field: &str,
    s: &str,
    local: NaiveDateTime,
    tz: Tz,
) -> Result<DateTime<FixedOffset>, ArgError> {
    match tz.from_local_datetime(&local) {
        LocalResult::Single(t) => Ok(t.fixed_offset()),
        // A repeated local time (DST fall-back): take the first occurrence.
        LocalResult::Ambiguous(first, _) => Ok(first.fixed_offset()),
        LocalResult::None => err(format!(
            "{field} `{s}` does not exist in time zone {tz} (daylight-saving gap)"
        )),
    }
}

/// A point in time: RFC 3339 (with offset) or a local `YYYY-MM-DDTHH:MM[:SS]`
/// in `tz`.
fn parse_datetime(field: &str, s: &str, tz: Tz) -> Result<DateTime<FixedOffset>, ArgError> {
    let t = s.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(t) {
        return Ok(dt);
    }
    if let Some(local) = parse_local(t) {
        return resolve_local(field, s, local, tz);
    }
    if NaiveDate::parse_from_str(t, "%Y-%m-%d").is_ok() {
        return err(format!(
            "{field} `{s}` is a date without a time; set all_day to true for an all-day event, \
             or give a time such as `{t}T09:00`"
        ));
    }
    err(format!(
        "{field} `{s}` is not a valid time; use RFC 3339 (`2026-11-06T15:00:00+08:00`) or a local \
         time `YYYY-MM-DDTHH:MM[:SS]` together with time_zone"
    ))
}

/// A list bound: RFC 3339, local date-time or date (start of that day), in
/// `tz` when no offset is given.
fn parse_bound(field: &str, s: &str, tz: Tz) -> Result<DateTime<FixedOffset>, ArgError> {
    let t = s.trim();
    if let Ok(d) = NaiveDate::parse_from_str(t, "%Y-%m-%d") {
        return resolve_local(field, s, d.and_hms_opt(0, 0, 0).expect("midnight"), tz);
    }
    parse_datetime(field, s, tz).map_err(|_| {
        ArgError(format!(
            "{field} `{s}` is not a valid time; use RFC 3339 (`2026-11-06T15:00:00+08:00`), \
             `YYYY-MM-DDTHH:MM[:SS]` or `YYYY-MM-DD`"
        ))
    })
}

fn rfc3339(t: DateTime<FixedOffset>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Validate `gcal_list_events` arguments. Local bounds are in `default_tz`
/// (the calendar's zone); defaults are now … now + 7 days.
pub(crate) fn list_query(
    args: ListArgs,
    default_tz: Tz,
    now: DateTime<Utc>,
) -> Result<ListQuery, ArgError> {
    let min = match &args.time_min {
        Some(s) => parse_bound("time_min", s, default_tz)?,
        None => now.fixed_offset(),
    };
    let max = match &args.time_max {
        Some(s) => parse_bound("time_max", s, default_tz)?,
        None => min + Duration::days(DEFAULT_LIST_DAYS),
    };
    if max <= min {
        return err(format!(
            "time_max ({}) must be after time_min ({})",
            rfc3339(max),
            rfc3339(min)
        ));
    }
    let max_results = args.max_results.unwrap_or(MAX_LIST_RESULTS);
    if max_results == 0 || max_results > MAX_LIST_RESULTS {
        return err(format!(
            "max_results must be between 1 and {MAX_LIST_RESULTS}"
        ));
    }
    let query = match args.query.map(|q| q.trim().to_owned()) {
        Some(q) if q.is_empty() => None,
        Some(q) if q.chars().count() > MAX_QUERY_CHARS => {
            return err(format!("query is longer than {MAX_QUERY_CHARS} characters"));
        }
        other => other,
    };
    Ok(ListQuery {
        time_min: rfc3339(min),
        time_max: rfc3339(max),
        query,
        max_results,
        time_zone: default_tz.name().to_owned(),
    })
}

fn check_text(field: &str, s: &str, max: usize) -> Result<(), ArgError> {
    if s.chars().count() > max {
        return err(format!("{field} is longer than {max} characters"));
    }
    Ok(())
}

fn summary(s: &str) -> Result<String, ArgError> {
    let t = s.trim();
    if t.is_empty() {
        return err("summary must not be empty");
    }
    check_text("summary", t, MAX_SUMMARY_CHARS)?;
    Ok(t.to_owned())
}

/// A model-given `calendar_id` (or `None` when absent or blank): no control
/// characters, bounded. Whether it is one of the agent's calendars is
/// checked by the tools before any request.
pub(crate) fn calendar_id(s: Option<&str>) -> Result<Option<String>, ArgError> {
    let Some(t) = s.map(str::trim).filter(|t| !t.is_empty()) else {
        return Ok(None);
    };
    if t.chars().count() > MAX_CALENDAR_ID_CHARS || t.chars().any(char::is_control) {
        return err(format!(
            "calendar_id `{}` is not a valid calendar id (list calendars with \
             gcal_list_calendars to get valid ids)",
            t.chars().take(100).collect::<String>().escape_debug()
        ));
    }
    Ok(Some(t.to_owned()))
}

/// `event_id`: non-empty, no control characters (it is always sent as one
/// percent-encoded path segment of one of the agent's calendars).
pub(crate) fn event_id(s: &str) -> Result<String, ArgError> {
    let t = s.trim();
    if t.is_empty() {
        return err("event_id must not be empty");
    }
    if t.chars().count() > MAX_EVENT_ID_CHARS || t.chars().any(char::is_control) {
        return err(format!(
            "event_id `{}` is not a valid event id",
            t.escape_debug()
        ));
    }
    Ok(t.to_owned())
}

fn recurrence(lines: &[String]) -> Result<Vec<String>, ArgError> {
    if lines.len() > MAX_RECURRENCE_LINES {
        return err(format!(
            "recurrence has more than {MAX_RECURRENCE_LINES} lines"
        ));
    }
    lines
        .iter()
        .map(|l| {
            let t = l.trim();
            if t.contains(['\n', '\r']) || t.chars().any(char::is_control) {
                return err(format!(
                    "recurrence line `{}` must be a single line",
                    t.escape_debug()
                ));
            }
            match RECURRENCE_PREFIXES.iter().find(|p| t.starts_with(**p)) {
                Some(p) if t.len() > p.len() => Ok(t.to_owned()),
                _ => err(format!(
                    "recurrence line `{t}` must start with RRULE:, EXDATE: or RDATE: \
                     (e.g. `RRULE:FREQ=WEEKLY;BYDAY=MO`)"
                )),
            }
        })
        .collect()
}

fn reminders(list: &[Reminder]) -> Result<Value, ArgError> {
    if list.len() > MAX_REMINDERS {
        return err(format!("at most {MAX_REMINDERS} reminders are allowed"));
    }
    let overrides = list
        .iter()
        .map(|r| {
            if r.minutes > MAX_REMINDER_MINUTES {
                return err(format!(
                    "reminder minutes must be between 0 and {MAX_REMINDER_MINUTES} (4 weeks), got {}",
                    r.minutes
                ));
            }
            Ok(json!({ "method": r.method.as_str(), "minutes": r.minutes }))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(json!({ "useDefault": false, "overrides": overrides }))
}

/// Validated start/end as Google `EventDateTime` objects.
fn times(
    start: &str,
    end: &str,
    time_zone: Option<&str>,
    all_day: bool,
    default_tz: Tz,
) -> Result<(Value, Value), ArgError> {
    let tz = match time_zone {
        Some(z) => parse_zone(z)?,
        None => default_tz,
    };
    if all_day {
        let s = parse_date("start", start)?;
        let e = parse_date("end", end)?;
        if e <= s {
            return err(format!(
                "end ({e}) must be after start ({s}); for all-day events end is exclusive \
                 (a one-day event on {s} has end {})",
                s.succ_opt().unwrap_or(s)
            ));
        }
        return Ok((
            json!({ "date": s.to_string() }),
            json!({ "date": e.to_string() }),
        ));
    }
    let s = parse_datetime("start", start, tz)?;
    let e = parse_datetime("end", end, tz)?;
    if e <= s {
        return err(format!(
            "end ({}) must be after start ({})",
            rfc3339(e),
            rfc3339(s)
        ));
    }
    let zone = tz.name();
    Ok((
        json!({ "dateTime": rfc3339(s), "timeZone": zone }),
        json!({ "dateTime": rfc3339(e), "timeZone": zone }),
    ))
}

/// The `events.insert` body for `gcal_create_event`.
pub(crate) fn create_body(args: CreateArgs, default_tz: Tz) -> Result<Value, ArgError> {
    let mut body = Map::new();
    body.insert("summary".into(), json!(summary(&args.summary)?));
    let (start, end) = times(
        &args.start,
        &args.end,
        args.time_zone.as_deref(),
        args.all_day.unwrap_or(false),
        default_tz,
    )?;
    body.insert("start".into(), start);
    body.insert("end".into(), end);
    optional_fields(
        &mut body,
        args.description,
        args.location,
        args.recurrence,
        args.reminders,
    )?;
    Ok(Value::Object(body))
}

fn optional_fields(
    body: &mut Map<String, Value>,
    description: Option<String>,
    location: Option<String>,
    rec: Option<Vec<String>>,
    rem: Option<Vec<Reminder>>,
) -> Result<(), ArgError> {
    if let Some(d) = description {
        check_text("description", &d, MAX_DESCRIPTION_CHARS)?;
        body.insert("description".into(), json!(d));
    }
    if let Some(l) = location {
        check_text("location", &l, MAX_LOCATION_CHARS)?;
        body.insert("location".into(), json!(l));
    }
    if let Some(r) = rec {
        body.insert("recurrence".into(), json!(recurrence(&r)?));
    }
    if let Some(r) = rem {
        body.insert("reminders".into(), reminders(&r)?);
    }
    Ok(())
}

/// The validated event id and `events.patch` body (only the provided
/// fields) for `gcal_update_event`.
pub(crate) fn update_patch(args: UpdateArgs, default_tz: Tz) -> Result<(String, Value), ArgError> {
    let id = event_id(&args.event_id)?;
    let mut body = Map::new();
    if let Some(s) = &args.summary {
        body.insert("summary".into(), json!(summary(s)?));
    }
    match (&args.start, &args.end) {
        (Some(s), Some(e)) => {
            let (start, end) = times(
                s,
                e,
                args.time_zone.as_deref(),
                args.all_day.unwrap_or(false),
                default_tz,
            )?;
            body.insert("start".into(), start);
            body.insert("end".into(), end);
        }
        (None, None) => {
            if args.time_zone.is_some() || args.all_day.is_some() {
                return err(
                    "time_zone and all_day only apply together with new start and end times; \
                     give both start and end",
                );
            }
        }
        _ => {
            return err(
                "to change the time give both start and end (e.g. to move an event one hour \
                 later, send the new start and the new end)",
            );
        }
    }
    optional_fields(
        &mut body,
        args.description,
        args.location,
        args.recurrence,
        args.reminders,
    )?;
    if body.is_empty() {
        return err("nothing to update: give at least one field to change besides event_id");
    }
    Ok((id, Value::Object(body)))
}

// ---------------------------------------------------------------------------
// Results
// ---------------------------------------------------------------------------

fn str_field(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// The instant an event view starts, for merging lists of several calendars
/// (gcal-multi-calendar D3): a date (all-day event) is midnight in `zone`.
/// `None` when the start cannot be read.
pub(crate) fn view_start(view: &Value, zone: Tz) -> Option<DateTime<Utc>> {
    let s = view["start"].as_str()?;
    if view["all_day"] == json!(true) {
        let d = NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()?;
        return zone
            .from_local_datetime(&d.and_hms_opt(0, 0, 0)?)
            .earliest()
            .map(|t| t.with_timezone(&Utc));
    }
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

/// Compact, model-facing view of a Google event: a fixed set of fields
/// (never the raw resource, which carries e.g. creator / organizer data),
/// with the id and name of the agent calendar it is on
/// (gcal-multi-calendar D3).
pub(crate) fn event_view(
    ev: &Value,
    fallback_zone: &str,
    calendar_id: &str,
    calendar_name: &str,
) -> Value {
    let all_day = ev["start"].get("date").is_some();
    let mut out = Map::new();
    out.insert("id".into(), json!(str_field(ev, "id").unwrap_or_default()));
    out.insert("calendar_id".into(), json!(calendar_id));
    out.insert("calendar_name".into(), json!(calendar_name));
    out.insert(
        "summary".into(),
        json!(str_field(ev, "summary").unwrap_or_default()),
    );
    out.insert("all_day".into(), json!(all_day));
    for key in ["start", "end"] {
        let t = &ev[key];
        let when = if all_day {
            str_field(t, "date")
        } else {
            str_field(t, "dateTime")
        };
        out.insert(key.into(), json!(when));
    }
    if !all_day {
        let zone = str_field(&ev["start"], "timeZone").unwrap_or_else(|| fallback_zone.to_owned());
        out.insert("time_zone".into(), json!(zone));
    }
    for (src, dst) in [("description", "description"), ("location", "location")] {
        if let Some(s) = str_field(ev, src).filter(|s| !s.is_empty()) {
            out.insert(dst.into(), json!(s));
        }
    }
    if let Some(r) = ev
        .get("recurrence")
        .and_then(Value::as_array)
        .filter(|r| !r.is_empty())
    {
        out.insert("recurrence".into(), json!(r));
    }
    if let Some(r) = str_field(ev, "recurringEventId") {
        out.insert("recurring_event_id".into(), json!(r));
    }
    let rem = &ev["reminders"];
    let use_default = rem
        .get("useDefault")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let overrides: Vec<Value> = rem
        .get("overrides")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|o| json!({ "method": o["method"], "minutes": o["minutes"] }))
                .collect()
        })
        .unwrap_or_default();
    out.insert(
        "reminders".into(),
        if use_default {
            json!({ "use_default": true })
        } else {
            json!({ "use_default": false, "overrides": overrides })
        },
    );
    if let Some(s) = str_field(ev, "status").filter(|s| s != "confirmed") {
        out.insert("status".into(), json!(s));
    }
    if let Some(l) = str_field(ev, "htmlLink") {
        out.insert("html_link".into(), json!(l));
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TPE: Tz = chrono_tz::Asia::Taipei;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 5, 1, 0, 0).unwrap()
    }

    fn create(v: Value) -> Result<Value, ArgError> {
        create_body(parse(v)?, TPE)
    }

    fn update(v: Value) -> Result<(String, Value), ArgError> {
        update_patch(parse(v)?, TPE)
    }

    fn base() -> Value {
        json!({"summary": "繳電話費", "start": "2026-11-06T15:00", "end": "2026-11-06T16:00"})
    }

    fn with(mut v: Value, k: &str, x: Value) -> Value {
        v[k] = x;
        v
    }

    #[test]
    fn local_time_uses_default_zone() {
        let b = create(base()).unwrap();
        assert_eq!(
            b["start"],
            json!({"dateTime": "2026-11-06T15:00:00+08:00", "timeZone": "Asia/Taipei"})
        );
        assert_eq!(b["end"]["dateTime"], "2026-11-06T16:00:00+08:00");
        assert_eq!(b["summary"], "繳電話費");
        assert!(b.get("reminders").is_none());
        assert!(b.get("recurrence").is_none());
    }

    #[test]
    fn local_time_with_explicit_zone_and_seconds() {
        let b = create(with(
            json!({"summary": "x", "start": "2026-07-01T09:30:15", "end": "2026-07-01T10:00:00"}),
            "time_zone",
            json!("Europe/Berlin"),
        ))
        .unwrap();
        assert_eq!(
            b["start"],
            json!({"dateTime": "2026-07-01T09:30:15+02:00", "timeZone": "Europe/Berlin"})
        );
    }

    #[test]
    fn rfc3339_keeps_offset() {
        let b = create(json!({"summary": "x", "start": "2026-11-06T07:00:00Z", "end": "2026-11-06T16:00:00+08:00"})).unwrap();
        assert_eq!(b["start"]["dateTime"], "2026-11-06T07:00:00Z");
        assert_eq!(b["start"]["timeZone"], "Asia/Taipei");
    }

    #[test]
    fn end_must_be_after_start() {
        for (s, e) in [
            ("2026-11-06T16:00", "2026-11-06T15:00"),
            ("2026-11-06T15:00", "2026-11-06T15:00"),
            // 15:00 Taipei == 07:00Z, so 06:30Z ends before it starts.
            ("2026-11-06T15:00", "2026-11-06T06:30:00Z"),
        ] {
            let e = create(json!({"summary": "x", "start": s, "end": e})).unwrap_err();
            assert!(e.0.contains("must be after start"), "{e}");
        }
    }

    #[test]
    fn invalid_times_and_zones() {
        for (k, v, needle) in [
            ("start", "tomorrow 3pm", "not a valid time"),
            ("start", "2026-13-06T15:00", "not a valid time"),
            ("end", "2026-11-06", "all_day"),
            ("time_zone", "Mars/Olympus", "IANA"),
            ("time_zone", "+08:00", "IANA"),
        ] {
            let e = create(with(base(), k, json!(v))).unwrap_err();
            assert!(e.0.contains(needle), "{k}={v}: {e}");
        }
    }

    #[test]
    fn dst_gap_is_rejected() {
        let e = create(json!({
            "summary": "x", "start": "2026-03-08T02:30", "end": "2026-03-08T04:00",
            "time_zone": "America/New_York"
        }))
        .unwrap_err();
        assert!(e.0.contains("does not exist"), "{e}");
    }

    #[test]
    fn all_day_events() {
        let b = create(
            json!({"summary": "x", "start": "2026-11-06", "end": "2026-11-07", "all_day": true}),
        )
        .unwrap();
        assert_eq!(b["start"], json!({"date": "2026-11-06"}));
        assert_eq!(b["end"], json!({"date": "2026-11-07"}));
        let e = create(
            json!({"summary": "x", "start": "2026-11-06", "end": "2026-11-06", "all_day": true}),
        )
        .unwrap_err();
        assert!(e.0.contains("2026-11-07"), "{e}");
        let e = create(json!({"summary": "x", "start": "2026-11-06T10:00", "end": "2026-11-07", "all_day": true})).unwrap_err();
        assert!(e.0.contains("YYYY-MM-DD"), "{e}");
    }

    #[test]
    fn reminders_are_overrides_without_default() {
        let b = create(with(
            base(),
            "reminders",
            json!([{"method": "popup", "minutes": 30}, {"method": "email", "minutes": 0}, {"method": "popup", "minutes": 40320}]),
        ))
        .unwrap();
        assert_eq!(
            b["reminders"],
            json!({"useDefault": false, "overrides": [
                {"method": "popup", "minutes": 30},
                {"method": "email", "minutes": 0},
                {"method": "popup", "minutes": 40320}
            ]})
        );
        let empty = create(with(base(), "reminders", json!([]))).unwrap();
        assert_eq!(
            empty["reminders"],
            json!({"useDefault": false, "overrides": []})
        );
    }

    #[test]
    fn invalid_reminders() {
        let six = Value::Array(vec![json!({"method":"popup","minutes":1}); 6]);
        assert!(
            create(with(base(), "reminders", six))
                .unwrap_err()
                .0
                .contains("at most 5")
        );
        let e = create(with(
            base(),
            "reminders",
            json!([{"method":"popup","minutes":40321}]),
        ))
        .unwrap_err();
        assert!(e.0.contains("40320"), "{e}");
        for bad in [
            json!([{"method":"sms","minutes":10}]),
            json!([{"method":"popup","minutes":-1}]),
            json!([{"method":"popup"}]),
            json!([{"method":"popup","minutes":10,"extra":1}]),
        ] {
            assert!(
                create(with(base(), "reminders", bad.clone())).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn recurrence_prefixes() {
        let b = create(with(
            base(),
            "recurrence",
            json!([
                "RRULE:FREQ=WEEKLY;BYDAY=MO",
                "EXDATE:20261113T150000",
                "RDATE:20261120T150000"
            ]),
        ))
        .unwrap();
        assert_eq!(b["recurrence"].as_array().unwrap().len(), 3);
        for bad in [
            json!(["FREQ=WEEKLY"]),
            json!(["rrule:FREQ=DAILY"]),
            json!(["RRULE:"]),
            json!(["RRULE:FREQ=DAILY\nATTENDEE:mailto:x@example.com"]),
            json!(["EXRULE:FREQ=DAILY"]),
        ] {
            let e = create(with(base(), "recurrence", bad.clone())).unwrap_err();
            assert!(
                e.0.contains("RRULE") || e.0.contains("single line"),
                "{bad}: {e}"
            );
        }
    }

    #[test]
    fn unknown_and_forbidden_fields_are_rejected() {
        for k in [
            "calendarId",
            "attendees",
            "conferenceData",
            "conference_data",
            "colorId",
        ] {
            let e = create(with(base(), k, json!("x"))).unwrap_err();
            assert!(e.0.contains("unknown field"), "{k}: {e}");
        }
        assert!(parse::<ListArgs>(json!({"calendarId": "primary"})).is_err());
        assert!(parse::<DeleteArgs>(json!({"event_id": "e", "calendarId": "primary"})).is_err());
        assert!(update(json!({"event_id": "e", "summary": "x", "attendees": []})).is_err());
        assert!(parse::<NoArgs>(json!({"x": 1})).is_err());
        assert!(parse::<NoArgs>(Value::Null).is_ok());
    }

    #[test]
    fn calendar_id_is_optional_and_syntax_checked() {
        // Accepted by every event tool's arguments (the whitelist check is
        // the tools' job).
        let a: ListArgs = parse(json!({"calendar_id": "primary"})).unwrap();
        assert_eq!(a.calendar_id.as_deref(), Some("primary"));
        let a: CreateArgs = parse(with(base(), "calendar_id", json!("c@x"))).unwrap();
        assert_eq!(a.calendar_id.as_deref(), Some("c@x"));
        assert!(parse::<DeleteArgs>(json!({"event_id": "e", "calendar_id": "c"})).is_ok());
        assert!(
            parse::<UpdateArgs>(json!({"event_id": "e", "calendar_id": "c", "summary": "s"}))
                .is_ok()
        );
        assert_eq!(calendar_id(None).unwrap(), None);
        assert_eq!(calendar_id(Some("  ")).unwrap(), None);
        assert_eq!(
            calendar_id(Some(" c1@group.calendar.google.com ")).unwrap(),
            Some("c1@group.calendar.google.com".to_owned())
        );
        assert!(calendar_id(Some("a\u{0}b")).is_err());
        assert!(calendar_id(Some(&"c".repeat(MAX_CALENDAR_ID_CHARS + 1))).is_err());
    }

    #[test]
    fn missing_or_empty_summary() {
        assert!(create(json!({"start": "2026-11-06T15:00", "end": "2026-11-06T16:00"})).is_err());
        assert!(
            create(with(base(), "summary", json!("  ")))
                .unwrap_err()
                .0
                .contains("summary")
        );
    }

    #[test]
    fn update_sends_only_given_fields() {
        let (id, p) = update(json!({"event_id": "evt1", "summary": "new"})).unwrap();
        assert_eq!(id, "evt1");
        assert_eq!(p, json!({"summary": "new"}));
        let (_, p) = update(
            json!({"event_id": "evt1", "start": "2026-11-06T16:00", "end": "2026-11-06T17:00"}),
        )
        .unwrap();
        assert_eq!(p.as_object().unwrap().len(), 2);
        assert_eq!(p["start"]["dateTime"], "2026-11-06T16:00:00+08:00");
        let (_, p) =
            update(json!({"event_id": "evt1", "reminders": [{"method":"email","minutes":60}]}))
                .unwrap();
        assert_eq!(
            p,
            json!({"reminders": {"useDefault": false, "overrides": [{"method":"email","minutes":60}]}})
        );
    }

    #[test]
    fn update_validation() {
        assert!(
            update(json!({"event_id": "evt1"}))
                .unwrap_err()
                .0
                .contains("nothing to update")
        );
        assert!(
            update(json!({"event_id": " ", "summary": "x"}))
                .unwrap_err()
                .0
                .contains("event_id")
        );
        assert!(update(json!({"summary": "x"})).is_err());
        assert!(
            update(json!({"event_id": "e", "start": "2026-11-06T16:00"}))
                .unwrap_err()
                .0
                .contains("both start and end")
        );
        assert!(update(json!({"event_id": "e", "time_zone": "UTC"})).is_err());
        assert!(
            update(
                json!({"event_id": "e", "start": "2026-11-06T17:00", "end": "2026-11-06T16:00"})
            )
            .unwrap_err()
            .0
            .contains("after start")
        );
    }

    #[test]
    fn list_defaults() {
        let q = list_query(ListArgs::default(), TPE, now()).unwrap();
        assert_eq!(q.time_min, "2026-11-05T01:00:00Z");
        assert_eq!(q.time_max, "2026-11-12T01:00:00Z");
        assert_eq!(q.max_results, 50);
        assert_eq!(q.time_zone, "Asia/Taipei");
        let p = q.params();
        assert!(p.contains(&("singleEvents", "true".into())));
        assert!(p.contains(&("orderBy", "startTime".into())));
        assert!(p.contains(&("maxResults", "50".into())));
        assert!(!p.iter().any(|(k, _)| *k == "q"));
    }

    #[test]
    fn list_bounds_and_validation() {
        let q = list_query(
            parse(json!({"time_min": "2026-11-09", "time_max": "2026-11-16T00:00", "query": " 電話 ", "max_results": 10})).unwrap(),
            TPE,
            now(),
        )
        .unwrap();
        assert_eq!(q.time_min, "2026-11-09T00:00:00+08:00");
        assert_eq!(q.time_max, "2026-11-16T00:00:00+08:00");
        assert_eq!(q.query.as_deref(), Some("電話"));
        // time_min only: window of 7 days from it.
        let q = list_query(
            parse(json!({"time_min": "2026-12-01T00:00:00Z"})).unwrap(),
            TPE,
            now(),
        )
        .unwrap();
        assert_eq!(q.time_max, "2026-12-08T00:00:00Z");
        for bad in [
            json!({"max_results": 0}),
            json!({"max_results": 51}),
            json!({"time_min": "2026-11-10", "time_max": "2026-11-09"}),
            json!({"time_max": "2026-01-01"}),
            json!({"time_min": "next week"}),
        ] {
            assert!(
                list_query(parse(bad.clone()).unwrap(), TPE, now()).is_err(),
                "{bad}"
            );
        }
        assert!(parse::<ListArgs>(json!({"max_results": -1})).is_err());
    }

    #[test]
    fn event_view_is_compact() {
        let ev = json!({
            "id": "evt1", "summary": "S", "htmlLink": "https://x/e",
            "start": {"dateTime": "2026-11-06T15:00:00+08:00", "timeZone": "Asia/Taipei"},
            "end": {"dateTime": "2026-11-06T16:00:00+08:00", "timeZone": "Asia/Taipei"},
            "reminders": {"useDefault": false, "overrides": [{"method": "popup", "minutes": 30}]},
            "recurrence": ["RRULE:FREQ=DAILY"],
            "creator": {"email": "owner@example.com"}, "status": "confirmed", "etag": "\"1\""
        });
        let v = event_view(&ev, "UTC", "c1@group", "行程");
        assert_eq!(v["id"], "evt1");
        assert_eq!(v["calendar_id"], "c1@group");
        assert_eq!(v["calendar_name"], "行程");
        assert_eq!(v["start"], "2026-11-06T15:00:00+08:00");
        assert_eq!(v["time_zone"], "Asia/Taipei");
        assert_eq!(v["all_day"], false);
        assert_eq!(v["html_link"], "https://x/e");
        assert_eq!(v["reminders"]["overrides"][0]["minutes"], 30);
        assert_eq!(v["recurrence"][0], "RRULE:FREQ=DAILY");
        assert!(v.get("creator").is_none() && v.get("etag").is_none() && v.get("status").is_none());
        let d = event_view(
            &json!({"id": "e", "start": {"date": "2026-11-06"}, "end": {"date": "2026-11-07"}}),
            "UTC",
            "c",
            "n",
        );
        assert_eq!(d["all_day"], true);
        assert_eq!(d["start"], "2026-11-06");
        assert_eq!(d["reminders"], json!({"use_default": true}));
        assert!(d.get("time_zone").is_none());
    }

    #[test]
    fn view_start_orders_timed_and_all_day_events() {
        let timed = json!({"start": "2026-11-06T01:00:00+08:00", "all_day": false});
        let day = json!({"start": "2026-11-06", "all_day": true});
        let utc = json!({"start": "2026-11-05T16:30:00Z", "all_day": false});
        let t = view_start(&timed, TPE).unwrap();
        let d = view_start(&day, TPE).unwrap();
        let u = view_start(&utc, TPE).unwrap();
        // Midnight in Taipei is 16:00 UTC the day before.
        assert!(d < u && u < t, "{d} {u} {t}");
        assert!(view_start(&json!({"start": null}), TPE).is_none());
        assert!(view_start(&json!({"start": "garbage", "all_day": false}), TPE).is_none());
    }
}
