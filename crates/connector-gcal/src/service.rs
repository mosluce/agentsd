//! Google Calendar operations behind the console's "Google services" tab.

use std::sync::Arc;
use std::time::SystemTime;

use agents_core::{AgentId, AgentSpec};
use agents_web::LinkPayload;
use agents_web::signed_link;
use url::Url;

use crate::Inner;
use crate::calendars::{CoreError, check_calendar_name};
use crate::settings::CONNECTOR_ID;
use crate::tokens::TokenError;
use crate::web::{CONNECT_PATH, PURPOSE_CONNECT};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CalendarError {
    #[error("the gcal connector is not enabled for agent `{0}`")]
    NotEnabled(AgentId),
    #[error("agent `{0}` was not found")]
    NotFound(AgentId),
    /// Rename: the name is empty, too long or has control characters.
    #[error("the calendar name is not valid")]
    InvalidName,
    /// Rename: another calendar of the agent already has this name.
    #[error("another calendar of this agent already has this name")]
    DuplicateName,
    /// The calendar id is not recorded for this agent.
    #[error("calendar `{0}` is not one of this agent's calendars")]
    CalendarNotFound(String),
    /// Rename: not connected, or the authorization was revoked/expired.
    #[error("Google Calendar is not connected for agent `{0}`")]
    NotConnected(AgentId),
    /// Rename: the calendar is gone or no longer accessible at Google; its
    /// record was removed (gcal-multi-calendar D6).
    #[error("the calendar no longer exists or is not accessible; it was removed from agent `{0}`")]
    CalendarGone(AgentId),
    /// Rename: Google failed for another reason.
    #[error("Google Calendar request failed: {0}")]
    Google(String),
    #[error("{0}")]
    Internal(String),
}

/// One of the agent's recorded calendars, as the console lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarInfo {
    /// Google's calendar id (`…@group.calendar.google.com`).
    pub calendar_id: String,
    pub name: String,
    pub is_default: bool,
}

/// What the console shows about an agent's Calendar connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarStatus {
    /// A refresh token is stored.
    pub connected: bool,
    /// The agent's recorded calendars, oldest first (they remain after
    /// disconnecting).
    pub calendars: Vec<CalendarInfo>,
}

/// Longest calendar name the console accepts (same limit as the tools).
pub const MAX_CALENDAR_NAME_CHARS: usize = crate::calendars::MAX_SUMMARY_CHARS;

/// Validity time of console links: the browser follows them at once.
const CONSOLE_LINK_TTL: std::time::Duration = std::time::Duration::from_secs(300);

/// Result of disconnecting.
///
/// The token is **not** revoked at Google (design D3): revoking ends the
/// whole grant of the Google account for this OAuth client, which could also
/// end the same account's Drive authorization. The agent's calendars and
/// their records are kept so a later connect keeps using them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarDisconnected {
    /// Whether a stored credential existed (and was deleted).
    pub had_credential: bool,
}

/// Console backend. Cheap to clone.
#[derive(Clone)]
pub struct CalendarService {
    inner: Arc<Inner>,
}

impl CalendarService {
    pub(crate) fn new(inner: Arc<Inner>) -> Self {
        Self { inner }
    }

    /// Signed link (purpose `gcal-connect`, 5 minutes) a console member's
    /// browser follows to connect `agent`; the flow returns to `return_to`
    /// (connectors-to-console D2, D3). Connecting only stores the credential
    /// (gcal-multi-calendar D2). The connector must already be enabled.
    pub async fn console_connect_link(
        &self,
        agent: &AgentSpec,
        user_id: &str,
        return_to: &str,
    ) -> Result<Url, CalendarError> {
        if !agent.has_connector(CONNECTOR_ID) {
            return Err(CalendarError::NotEnabled(agent.id.clone()));
        }
        if !signed_link::valid_return_path(return_to) {
            return Err(CalendarError::Internal("invalid return path".into()));
        }
        self.agent_store(agent).await?;
        let s = &self.inner.settings;
        let payload = LinkPayload::new(
            agent.tenant_id,
            agent.key,
            user_id,
            PURPOSE_CONNECT,
            SystemTime::now(),
            CONSOLE_LINK_TTL,
        )
        .returning_to(return_to);
        let mut url = s.public(CONNECT_PATH);
        url.query_pairs_mut()
            .append_pair("t", &signed_link::sign(&payload, s.link_key()));
        Ok(url)
    }

    /// Connection state and the agent's calendars for the console (no
    /// Google request).
    pub async fn status(&self, agent: &AgentSpec) -> Result<CalendarStatus, CalendarError> {
        let store = match self.agent_store(agent).await {
            Ok(s) => s,
            Err(CalendarError::NotFound(_)) => {
                return Ok(CalendarStatus {
                    connected: false,
                    calendars: Vec::new(),
                });
            }
            Err(e) => return Err(e),
        };
        Ok(CalendarStatus {
            connected: store.has_calendar_credential().await.map_err(internal)?,
            calendars: store
                .agent_calendars()
                .await
                .map_err(internal)?
                .into_iter()
                .map(|c| CalendarInfo {
                    calendar_id: c.calendar_id,
                    name: c.summary,
                    is_default: c.is_default,
                })
                .collect(),
        })
    }

    /// Renames one of `agent`'s calendars at Google (`calendars.patch`) and
    /// records the new name; returns the name Google now reports. The name
    /// rules (including uniqueness among the agent's calendars) are checked
    /// before Google is called. A calendar that is gone at Google is removed
    /// from the agent ([`CalendarError::CalendarGone`]).
    pub async fn rename(
        &self,
        agent: &AgentSpec,
        calendar_id: &str,
        name: &str,
    ) -> Result<String, CalendarError> {
        let name = check_calendar_name(name).map_err(|_| CalendarError::InvalidName)?;
        let store = self.agent_store(agent).await?;
        let calendars = store.agent_calendars().await.map_err(internal)?;
        if !calendars.iter().any(|c| c.calendar_id == calendar_id) {
            return Err(CalendarError::CalendarNotFound(calendar_id.to_owned()));
        }
        if calendars
            .iter()
            .any(|c| c.calendar_id != calendar_id && c.summary.trim() == name)
        {
            return Err(CalendarError::DuplicateName);
        }
        if !store.has_calendar_credential().await.map_err(internal)? {
            return Err(CalendarError::NotConnected(agent.id.clone()));
        }
        self.inner
            .rename_calendar(&store, calendar_id, &name)
            .await
            .map_err(|e| self.core_error(agent, calendar_id, e))
    }

    /// Makes one of `agent`'s calendars its default. Store only: works
    /// while disconnected.
    pub async fn set_default(
        &self,
        agent: &AgentSpec,
        calendar_id: &str,
    ) -> Result<(), CalendarError> {
        let store = self.agent_store(agent).await?;
        if !store
            .set_default_calendar(calendar_id)
            .await
            .map_err(internal)?
        {
            return Err(CalendarError::CalendarNotFound(calendar_id.to_owned()));
        }
        tracing::info!(agent = %agent.id, "changed the agent's default calendar");
        Ok(())
    }

    /// Removes one of `agent`'s calendars from its records (the calendar and
    /// its events stay in the Google account); the oldest remaining calendar
    /// becomes the default when needed. Store only: works while
    /// disconnected.
    pub async fn remove(&self, agent: &AgentSpec, calendar_id: &str) -> Result<(), CalendarError> {
        let store = self.agent_store(agent).await?;
        if !store
            .remove_agent_calendar(calendar_id)
            .await
            .map_err(internal)?
        {
            return Err(CalendarError::CalendarNotFound(calendar_id.to_owned()));
        }
        tracing::info!(agent = %agent.id, "removed a calendar from the agent");
        Ok(())
    }

    /// Signed, time-limited link (purpose `gcal-connect`) that starts the
    /// OAuth flow for `agent`. Send it to `discord_user_id` only (ephemeral
    /// reply).
    pub async fn connect_link(
        &self,
        agent: &AgentSpec,
        discord_user_id: &str,
    ) -> Result<Url, CalendarError> {
        if !agent.has_connector(CONNECTOR_ID) {
            return Err(CalendarError::NotEnabled(agent.id.clone()));
        }
        self.agent_store(agent).await?;
        let s = &self.inner.settings;
        let payload = LinkPayload::new(
            agent.tenant_id,
            agent.key,
            discord_user_id,
            PURPOSE_CONNECT,
            SystemTime::now(),
            s.link_ttl,
        );
        let mut url = s.public(CONNECT_PATH);
        url.query_pairs_mut()
            .append_pair("t", &signed_link::sign(&payload, s.link_key()));
        Ok(url)
    }

    /// Delete `agent`'s Calendar credential and forget its cached access
    /// token. Never calls Google's revoke endpoint and keeps the agent's
    /// calendar records.
    pub async fn disconnect(
        &self,
        agent: &AgentSpec,
    ) -> Result<CalendarDisconnected, CalendarError> {
        let store = match self.agent_store(agent).await {
            Ok(s) => s,
            // Nothing stored for an agent that no longer exists.
            Err(CalendarError::NotFound(_)) => {
                return Ok(CalendarDisconnected {
                    had_credential: false,
                });
            }
            Err(e) => return Err(e),
        };
        let had_credential = store.delete_calendar_credential().await.map_err(internal)?;
        self.inner.tokens.invalidate(&store).await;
        if had_credential {
            tracing::info!(agent = %agent.id, "Google Calendar disconnected");
        }
        Ok(CalendarDisconnected { had_credential })
    }

    fn core_error(&self, agent: &AgentSpec, calendar_id: &str, e: CoreError) -> CalendarError {
        match e {
            CoreError::Token(TokenError::NotConnected | TokenError::Reauthorize) => {
                CalendarError::NotConnected(agent.id.clone())
            }
            CoreError::Token(TokenError::Other(m)) => CalendarError::Google(m),
            CoreError::Api(e) => CalendarError::Google(e.to_string()),
            CoreError::NotRecorded => CalendarError::CalendarNotFound(calendar_id.to_owned()),
            CoreError::DuplicateName { .. } => CalendarError::DuplicateName,
            CoreError::Gone(_) => CalendarError::CalendarGone(agent.id.clone()),
            CoreError::LimitReached => {
                CalendarError::Internal("the agent has too many calendars".into())
            }
            CoreError::Store(e) => internal(e),
        }
    }

    /// `agent`'s own store, resolved through its tenant.
    async fn agent_store(
        &self,
        agent: &AgentSpec,
    ) -> Result<agents_store::AgentStore, CalendarError> {
        self.inner
            .agent_store(agent.tenant_id, agent.key)
            .await
            .map_err(internal)?
            .ok_or_else(|| CalendarError::NotFound(agent.id.clone()))
    }
}

fn internal(e: agents_store::StoreError) -> CalendarError {
    CalendarError::Internal(e.to_string())
}
