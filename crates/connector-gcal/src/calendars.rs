//! The agent's calendars (gcal-multi-calendar D3–D6): the name rules,
//! creating a calendar and the default calendar under a per-agent lock,
//! renaming, and confirming that a calendar is gone at Google before
//! forgetting it.
//!
//! Shared by the `gcal_*` tools and the console backend
//! ([`crate::CalendarService`]). Only calendars recorded for the agent are
//! ever touched; callers check the whitelist before any Google request.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};

use agents_core::{AgentKey, TenantId};
use agents_store::{
    AgentCalendar, AgentStore, CalendarInsert, CalendarRename, MAX_AGENT_CALENDARS, SecretString,
    StoreError,
};

use crate::Inner;
use crate::calendar_api::ApiError;
use crate::tokens::TokenError;

/// Longest calendar name sent to Google (spec "日曆名稱規則": 200).
pub(crate) const MAX_SUMMARY_CHARS: usize = agents_web::console::MAX_CALENDAR_NAME_CHARS;

/// Why a calendar name is not usable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NameError {
    Empty,
    TooLong,
    ControlCharacters,
}

impl NameError {
    /// Model-facing reason.
    pub(crate) fn reason(self) -> String {
        match self {
            Self::Empty => "the calendar name must not be empty".to_owned(),
            Self::TooLong => {
                format!("the calendar name is longer than {MAX_SUMMARY_CHARS} characters")
            }
            Self::ControlCharacters => {
                "the calendar name must not contain control characters".to_owned()
            }
        }
    }
}

/// A calendar name usable with Google (spec "日曆名稱規則"): trimmed, not
/// empty, at most [`MAX_SUMMARY_CHARS`] characters, no control characters.
/// Uniqueness per agent is checked against the agent's records separately.
pub(crate) fn check_calendar_name(name: &str) -> Result<String, NameError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(NameError::Empty);
    }
    if name.chars().count() > MAX_SUMMARY_CHARS {
        return Err(NameError::TooLong);
    }
    if name.chars().any(char::is_control) {
        return Err(NameError::ControlCharacters);
    }
    Ok(name.to_owned())
}

/// A failed calendar operation.
#[derive(Debug)]
pub(crate) enum CoreError {
    /// No usable access token (not connected, revoked, refresh failed).
    Token(TokenError),
    /// Google answered with an error (a rate-limited 403 included).
    Api(ApiError),
    /// The calendar id is not recorded for this agent.
    NotRecorded,
    /// The agent already records [`MAX_AGENT_CALENDARS`] calendars.
    LimitReached,
    /// Another recorded calendar of the agent has this (trimmed) name.
    DuplicateName {
        calendar_id: String,
    },
    /// The calendar is gone or no longer accessible at Google (confirmed
    /// with `calendars.get`); its record was removed. The value is the
    /// record as it was before removal.
    Gone(AgentCalendar),
    Store(StoreError),
}

impl From<TokenError> for CoreError {
    fn from(e: TokenError) -> Self {
        Self::Token(e)
    }
}

impl From<StoreError> for CoreError {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

type AgentLock = Arc<tokio::sync::Mutex<()>>;

/// Per-agent locks serializing calendar creation and renaming (D4).
#[derive(Default)]
pub(crate) struct CalendarLocks {
    map: Mutex<HashMap<(TenantId, AgentKey), AgentLock>>,
}

impl CalendarLocks {
    fn get(&self, agent: &AgentStore) -> AgentLock {
        self.map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry((agent.tenant_id(), agent.key()))
            .or_default()
            .clone()
    }
}

impl Inner {
    /// Run `op` with the agent's access token; on 401 forget the cached
    /// token and retry once with a fresh one, then ask to reauthorize.
    pub(crate) async fn with_token<T, F, Fut>(
        &self,
        store: &AgentStore,
        op: F,
    ) -> Result<T, CoreError>
    where
        F: Fn(SecretString) -> Fut,
        Fut: Future<Output = Result<T, ApiError>>,
    {
        let mut retried = false;
        loop {
            let token = self.access_token(store).await?;
            match op(token).await {
                Err(ApiError::Unauthorized) if !retried => {
                    self.tokens.invalidate(store).await;
                    retried = true;
                }
                Err(ApiError::Unauthorized) => {
                    self.tokens.invalidate(store).await;
                    return Err(TokenError::Reauthorize.into());
                }
                Err(e) => return Err(CoreError::Api(e)),
                Ok(v) => return Ok(v),
            }
        }
    }

    /// Create a calendar named `name` (already checked with
    /// [`check_calendar_name`]) in the authorizing account, in the default
    /// time zone, and record it for the agent (the first one becomes the
    /// default). Holds the agent's lock so the limit and the name check
    /// cannot race (D4).
    pub(crate) async fn create_calendar(
        &self,
        store: &AgentStore,
        name: &str,
    ) -> Result<AgentCalendar, CoreError> {
        let lock = self.calendar_locks.get(store);
        let _guard = lock.lock().await;
        self.create_calendar_locked(store, name).await
    }

    async fn create_calendar_locked(
        &self,
        store: &AgentStore,
        name: &str,
    ) -> Result<AgentCalendar, CoreError> {
        let existing = store.agent_calendars().await?;
        if existing.len() >= MAX_AGENT_CALENDARS {
            return Err(CoreError::LimitReached);
        }
        if let Some(c) = existing.iter().find(|c| c.summary.trim() == name.trim()) {
            return Err(CoreError::DuplicateName {
                calendar_id: c.calendar_id.clone(),
            });
        }
        let api = &self.api;
        let zone = self.settings.default_time_zone.as_str();
        let created = self
            .with_token(store, |t| async move {
                api.insert_calendar(&t, name, zone).await
            })
            .await?;
        let summary = if created.summary.is_empty() {
            name.to_owned()
        } else {
            created.summary
        };
        match store.insert_agent_calendar(&created.id, &summary).await? {
            CalendarInsert::Inserted { is_default } => {
                tracing::info!(agent = %store.key(), is_default, "created a calendar for the agent");
                Ok(AgentCalendar {
                    calendar_id: created.id,
                    summary,
                    is_default,
                })
            }
            // Only reachable if Google changed the name to one already
            // recorded (the checks above ran under the lock).
            CalendarInsert::LimitReached => {
                tracing::warn!(agent = %store.key(), "created a calendar but could not record it: limit");
                Err(CoreError::LimitReached)
            }
            CalendarInsert::DuplicateName { calendar_id } => {
                tracing::warn!(agent = %store.key(), "created a calendar but could not record it: duplicate name");
                Err(CoreError::DuplicateName { calendar_id })
            }
        }
    }

    /// The agent's default calendar, creating "{product} · {agent name}"
    /// when the agent has no calendar yet (D4). The default is re-read under
    /// the lock, so concurrent calls create one calendar only.
    pub(crate) async fn ensure_default_calendar(
        &self,
        store: &AgentStore,
    ) -> Result<AgentCalendar, CoreError> {
        if let Some(c) = store.default_calendar().await? {
            return Ok(c);
        }
        let lock = self.calendar_locks.get(store);
        let _guard = lock.lock().await;
        if let Some(c) = store.default_calendar().await? {
            return Ok(c);
        }
        // Calendars without a default cannot happen through the store API;
        // repair rather than create another calendar.
        if let Some(oldest) = store.agent_calendars().await?.into_iter().next() {
            store.set_default_calendar(&oldest.calendar_id).await?;
            return Ok(AgentCalendar {
                is_default: true,
                ..oldest
            });
        }
        let name = self.default_calendar_name(store).await?;
        self.create_calendar_locked(store, &name).await
    }

    /// "{product} · {agent name}" (the slug when the name is blank), from
    /// the agent's record like the console shows it.
    async fn default_calendar_name(&self, store: &AgentStore) -> Result<String, CoreError> {
        let record = self
            .store
            .tenant(store.tenant_id())
            .agent_record(store.key())
            .await?;
        Ok(match record {
            Some(r) => {
                agents_web::console::default_calendar_name(&r.definition.name, r.slug().as_str())
            }
            None => agents_web::console::default_calendar_name("", store.slug().as_str()),
        })
    }

    /// Rename one of the agent's calendars to `name` (already checked with
    /// [`check_calendar_name`]): the duplicate check runs before Google is
    /// called, then `calendars.patch`, then the record. A calendar that is
    /// gone at Google is forgotten ([`CoreError::Gone`]). Returns the name
    /// Google now reports.
    pub(crate) async fn rename_calendar(
        &self,
        store: &AgentStore,
        calendar_id: &str,
        name: &str,
    ) -> Result<String, CoreError> {
        let lock = self.calendar_locks.get(store);
        let _guard = lock.lock().await;
        let existing = store.agent_calendars().await?;
        let Some(calendar) = existing.iter().find(|c| c.calendar_id == calendar_id) else {
            return Err(CoreError::NotRecorded);
        };
        if let Some(c) = existing
            .iter()
            .find(|c| c.calendar_id != calendar_id && c.summary.trim() == name.trim())
        {
            return Err(CoreError::DuplicateName {
                calendar_id: c.calendar_id.clone(),
            });
        }
        let api = &self.api;
        let patched = match self
            .with_token(store, |t| async move {
                api.patch_calendar(&t, calendar_id, name).await
            })
            .await
        {
            Ok(p) => p,
            Err(e) => return Err(self.gone_or(store, calendar, e).await),
        };
        let summary = if patched.summary.is_empty() {
            name.to_owned()
        } else {
            patched.summary
        };
        match store.rename_agent_calendar(calendar_id, &summary).await? {
            CalendarRename::Renamed => {}
            CalendarRename::NotFound => return Err(CoreError::NotRecorded),
            CalendarRename::DuplicateName { calendar_id } => {
                return Err(CoreError::DuplicateName { calendar_id });
            }
        }
        tracing::info!(agent = %store.key(), "renamed one of the agent's calendars");
        Ok(summary)
    }

    /// After `err` from an operation on `calendar`: when it may mean the
    /// calendar is gone (404, or a 403 that is not a rate limit), confirm
    /// with `calendars.get`; when confirmed, forget the calendar (the oldest
    /// remaining one becomes the default) and return [`CoreError::Gone`].
    /// Otherwise `err` (or the confirmation's own failure) is returned.
    pub(crate) async fn gone_or(
        &self,
        store: &AgentStore,
        calendar: &AgentCalendar,
        err: CoreError,
    ) -> CoreError {
        match &err {
            CoreError::Api(e) if e.may_mean_gone() => {}
            _ => return err,
        }
        match self.confirm_gone(store, calendar).await {
            Ok(true) => CoreError::Gone(calendar.clone()),
            Ok(false) => err,
            Err(other) => other,
        }
    }

    /// Whether `calendar` is gone or inaccessible at Google (`calendars.get`
    /// answers 404 or a 403 that is not a rate limit); if so its record is
    /// removed. Token-level failures and rate limits are errors and never
    /// remove anything (D6).
    pub(crate) async fn confirm_gone(
        &self,
        store: &AgentStore,
        calendar: &AgentCalendar,
    ) -> Result<bool, CoreError> {
        let api = &self.api;
        let id = calendar.calendar_id.as_str();
        match self
            .with_token(store, |t| async move { api.get_calendar(&t, id).await })
            .await
        {
            Ok(_) => Ok(false),
            Err(CoreError::Api(e)) if e.may_mean_gone() => {
                store.remove_agent_calendar(id).await?;
                tracing::info!(
                    agent = %store.key(),
                    was_default = calendar.is_default,
                    "an agent calendar is gone at Google; removed its record"
                );
                Ok(true)
            }
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar_name_rules() {
        assert_eq!(check_calendar_name("  專案 X  ").unwrap(), "專案 X");
        assert_eq!(check_calendar_name(" \t "), Err(NameError::Empty));
        assert_eq!(
            check_calendar_name("a\nb"),
            Err(NameError::ControlCharacters)
        );
        let max = "日".repeat(MAX_SUMMARY_CHARS);
        assert_eq!(check_calendar_name(&max).unwrap(), max);
        assert_eq!(
            check_calendar_name(&format!("{max}x")),
            Err(NameError::TooLong)
        );
        for e in [
            NameError::Empty,
            NameError::TooLong,
            NameError::ControlCharacters,
        ] {
            assert!(e.reason().starts_with("the calendar name"));
        }
    }
}
