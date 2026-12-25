//! Calendar's use of the shared access-token cache: refresh tokens come from
//! the agent's `calendar_credentials`; the tools add how to fix errors in
//! the console.

use agents_google_oauth::{RefreshTokenSource, TokenError as OAuthTokenError};
use agents_store::{AgentStore, MasterKey, SecretString};
use async_trait::async_trait;

use crate::Inner;

#[derive(Debug, thiserror::Error)]
pub(crate) enum TokenError {
    #[error("Google Calendar is not connected for this agent")]
    NotConnected,
    #[error("the Google Calendar authorization for this agent was revoked or has expired")]
    Reauthorize,
    #[error("{0}")]
    Other(String),
}

impl From<OAuthTokenError> for TokenError {
    fn from(e: OAuthTokenError) -> Self {
        match e {
            OAuthTokenError::NotConnected => Self::NotConnected,
            OAuthTokenError::Reauthorize => Self::Reauthorize,
            OAuthTokenError::Other(m) => Self::Other(m),
        }
    }
}

/// Reads the agent's encrypted Calendar refresh token.
pub(crate) struct CalendarCredentials<'a> {
    pub(crate) master_key: &'a MasterKey,
}

#[async_trait]
impl RefreshTokenSource for CalendarCredentials<'_> {
    async fn refresh_token(&self, agent: &AgentStore) -> Result<Option<SecretString>, String> {
        agent
            .calendar_credential(self.master_key)
            .await
            .map(|c| c.map(|c| c.refresh_token))
            .map_err(|e| {
                tracing::error!(agent = %agent.key(), error = %e, "cannot load Calendar credential");
                "cannot load the stored Google Calendar credential".to_owned()
            })
    }
}

impl Inner {
    /// A valid access token for `agent`, refreshing it with the agent's own
    /// stored Calendar refresh token when missing or about to expire.
    pub(crate) async fn access_token(
        &self,
        agent: &AgentStore,
    ) -> Result<SecretString, TokenError> {
        let source = CalendarCredentials {
            master_key: &self.settings.master_key,
        };
        Ok(self
            .tokens
            .access_token(agent, &self.oauth, &source)
            .await?)
    }
}
