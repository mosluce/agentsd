//! The console's "Google services" tab over the Drive and Calendar
//! connectors (connectors-to-console D1, D6): connecting enables the
//! agent's connector, disconnecting turns it off; every operation acts on
//! the given agent only, resolved through its own tenant.

use std::sync::Arc;

use agents_connector_gcal::{CONNECTOR_ID as GCAL, CalendarError, CalendarService};
use agents_connector_gdrive::{CONNECTOR_ID as GDRIVE, DriveError, DriveService};
use agents_core::AgentSpec;
use agents_store::{DriveFileFilter, DriveFileSource};
use agents_tenancy::AgentDirectory;
use agents_web::console::{
    CalendarEntry, CalendarState, DriveDisconnected, DriveFileView, DriveListQuery, DriveState,
    GoogleConnectors, GoogleError,
};
use async_trait::async_trait;

/// [`GoogleConnectors`] of the platform. `None` services are not offered.
pub struct ConsoleGoogle {
    drive: Option<DriveService>,
    calendar: Option<CalendarService>,
    directory: Arc<AgentDirectory>,
}

impl ConsoleGoogle {
    pub fn new(
        drive: Option<DriveService>,
        calendar: Option<CalendarService>,
        directory: Arc<AgentDirectory>,
    ) -> Self {
        Self {
            drive,
            calendar,
            directory,
        }
    }

    fn drive(&self) -> Result<&DriveService, GoogleError> {
        self.drive.as_ref().ok_or(GoogleError::NotAvailable)
    }

    fn calendar(&self) -> Result<&CalendarService, GoogleError> {
        self.calendar.as_ref().ok_or(GoogleError::NotAvailable)
    }

    /// Enables `connector` for `agent` (keeping every other field, including
    /// `disabled`) and returns the updated spec.
    async fn enable(&self, agent: &AgentSpec, connector: &str) -> Result<AgentSpec, GoogleError> {
        match self
            .directory
            .enable_connector(agent.tenant_id, agent.key, connector)
            .await
        {
            Ok(Some((spec, added))) => {
                if added {
                    tracing::info!(tenant = %agent.tenant_id, agent = %agent.id, connector, "connector enabled from the console");
                }
                Ok(spec)
            }
            Ok(None) => Err(GoogleError::Failed("the agent no longer exists".into())),
            Err(e) => {
                tracing::error!(tenant = %agent.tenant_id, agent = %agent.id, error = %e, "cannot enable connector");
                Err(GoogleError::Failed("internal error".into()))
            }
        }
    }

    /// Turns `connector` off for `agent`.
    async fn disable(&self, agent: &AgentSpec, connector: &str) -> Result<(), GoogleError> {
        match self
            .directory
            .disable_connector(agent.tenant_id, agent.key, connector)
            .await
        {
            Ok(Some((_, removed))) => {
                if removed {
                    tracing::info!(tenant = %agent.tenant_id, agent = %agent.id, connector, "connector disabled from the console");
                }
                Ok(())
            }
            // The agent is gone: nothing left to turn off.
            Ok(None) => Ok(()),
            Err(e) => {
                tracing::error!(tenant = %agent.tenant_id, agent = %agent.id, error = %e, "cannot disable connector");
                Err(GoogleError::Failed("internal error".into()))
            }
        }
    }
}

fn drive_error(e: DriveError) -> GoogleError {
    match e {
        DriveError::NotConnected(_) | DriveError::NotEnabled(_) => GoogleError::NotConnected,
        DriveError::NotFound(_) => GoogleError::Failed("the agent no longer exists".into()),
        DriveError::Internal(m) => {
            tracing::error!(error = %m, "Drive operation failed");
            GoogleError::Failed("internal error".into())
        }
    }
}

fn calendar_error(e: CalendarError) -> GoogleError {
    match e {
        CalendarError::InvalidName => GoogleError::InvalidName,
        CalendarError::DuplicateName => GoogleError::DuplicateName,
        CalendarError::CalendarNotFound(_) => GoogleError::CalendarNotFound,
        CalendarError::NotConnected(_) | CalendarError::NotEnabled(_) => GoogleError::NotConnected,
        CalendarError::CalendarGone(_) => GoogleError::CalendarGone,
        CalendarError::NotFound(_) => GoogleError::Failed("the agent no longer exists".into()),
        CalendarError::Google(m) => {
            tracing::warn!(error = %m, "Google Calendar request failed");
            GoogleError::Failed(m)
        }
        CalendarError::Internal(m) => {
            tracing::error!(error = %m, "Calendar operation failed");
            GoogleError::Failed("internal error".into())
        }
    }
}

#[async_trait]
impl GoogleConnectors for ConsoleGoogle {
    fn drive_available(&self) -> bool {
        self.drive.is_some()
    }

    fn calendar_available(&self) -> bool {
        self.calendar.is_some()
    }

    async fn drive_state(
        &self,
        agent: &AgentSpec,
        list: &DriveListQuery,
    ) -> Result<DriveState, GoogleError> {
        let filter = DriveFileFilter {
            name_contains: Some(list.name.clone()).filter(|n| !n.is_empty()),
            kind: list.kind,
        };
        let status = self
            .drive()?
            .list_page(agent, &filter, list.sort, list.page)
            .await
            .map_err(drive_error)?;
        Ok(DriveState {
            enabled: agent.has_connector(GDRIVE),
            connected: status.connected,
            total: status.total,
            matched: status.matched,
            page: status.page,
            pages: status.pages,
            files: status
                .files
                .into_iter()
                .map(|f| DriveFileView {
                    id: f.file_id,
                    name: f.name,
                    mime_type: f.mime_type,
                    created_by_agent: f.source == DriveFileSource::Created,
                    link_shared: f.link_shared,
                    added_at: f.added_at,
                })
                .collect(),
        })
    }

    async fn calendar_state(&self, agent: &AgentSpec) -> Result<CalendarState, GoogleError> {
        let status = self
            .calendar()?
            .status(agent)
            .await
            .map_err(calendar_error)?;
        Ok(CalendarState {
            enabled: agent.has_connector(GCAL),
            connected: status.connected,
            calendars: status
                .calendars
                .into_iter()
                .map(|c| CalendarEntry {
                    calendar_id: c.calendar_id,
                    name: c.name,
                    is_default: c.is_default,
                })
                .collect(),
        })
    }

    async fn drive_connect(
        &self,
        agent: &AgentSpec,
        user_id: &str,
        return_to: &str,
    ) -> Result<String, GoogleError> {
        let service = self.drive()?;
        let spec = self.enable(agent, GDRIVE).await?;
        let url = service
            .console_connect_link(&spec, user_id, return_to)
            .await
            .map_err(drive_error)?;
        Ok(url.to_string())
    }

    async fn drive_add_files(
        &self,
        agent: &AgentSpec,
        user_id: &str,
        return_to: &str,
    ) -> Result<String, GoogleError> {
        let url = self
            .drive()?
            .console_pick_link(agent, user_id, return_to)
            .await
            .map_err(drive_error)?;
        Ok(url.to_string())
    }

    async fn drive_remove_files(
        &self,
        agent: &AgentSpec,
        file_ids: &[String],
    ) -> Result<u64, GoogleError> {
        self.drive()?
            .remove_files(agent, file_ids)
            .await
            .map_err(drive_error)
    }

    async fn drive_disconnect(&self, agent: &AgentSpec) -> Result<DriveDisconnected, GoogleError> {
        let done = self.drive()?.disconnect(agent).await.map_err(drive_error)?;
        self.disable(agent, GDRIVE).await?;
        Ok(DriveDisconnected {
            had_credential: done.had_credential,
            revocation_failed: done.revocation.is_err(),
        })
    }

    async fn calendar_connect(
        &self,
        agent: &AgentSpec,
        user_id: &str,
        return_to: &str,
    ) -> Result<String, GoogleError> {
        let service = self.calendar()?;
        let spec = self.enable(agent, GCAL).await?;
        let url = service
            .console_connect_link(&spec, user_id, return_to)
            .await
            .map_err(calendar_error)?;
        Ok(url.to_string())
    }

    async fn calendar_rename(
        &self,
        agent: &AgentSpec,
        calendar_id: &str,
        name: &str,
    ) -> Result<String, GoogleError> {
        self.calendar()?
            .rename(agent, calendar_id, name)
            .await
            .map_err(calendar_error)
    }

    async fn calendar_set_default(
        &self,
        agent: &AgentSpec,
        calendar_id: &str,
    ) -> Result<(), GoogleError> {
        self.calendar()?
            .set_default(agent, calendar_id)
            .await
            .map_err(calendar_error)
    }

    async fn calendar_remove(
        &self,
        agent: &AgentSpec,
        calendar_id: &str,
    ) -> Result<(), GoogleError> {
        self.calendar()?
            .remove(agent, calendar_id)
            .await
            .map_err(calendar_error)
    }

    async fn calendar_disconnect(&self, agent: &AgentSpec) -> Result<bool, GoogleError> {
        let done = self
            .calendar()?
            .disconnect(agent)
            .await
            .map_err(calendar_error)?;
        self.disable(agent, GCAL).await?;
        Ok(done.had_credential)
    }
}
