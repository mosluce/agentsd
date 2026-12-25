//! Google Drive operations behind the console's "Google services" tab.

use std::sync::Arc;
use std::time::SystemTime;

use agents_core::{AgentId, AgentSpec};
use agents_store::{DriveFileFilter, DriveFileQuery, DriveSort};
use agents_web::LinkPayload;
use agents_web::signed_link;
use url::Url;

use crate::Inner;
use crate::settings::CONNECTOR_ID;
use crate::web::{CONNECT_PATH, PICKER_PATH, PURPOSE_CONNECT, PURPOSE_PICK};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DriveError {
    #[error("the gdrive connector is not enabled for agent `{0}`")]
    NotEnabled(AgentId),
    #[error("Google Drive is not connected for agent `{0}`")]
    NotConnected(AgentId),
    #[error("agent `{0}` was not found")]
    NotFound(AgentId),
    #[error("{0}")]
    Internal(String),
}

/// Result of disconnecting Google Drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disconnected {
    /// Whether a stored credential existed (and was deleted).
    pub had_credential: bool,
    /// Outcome of revoking the token at Google. The local credential and
    /// allow-list are deleted regardless; an `Err` should be reported to the
    /// admin (who can revoke access in their Google account settings).
    pub revocation: Result<(), String>,
}

/// Entries per page of the console's allow-list.
pub const CONSOLE_PAGE_SIZE: u32 = 25;

/// What the console shows about an agent's Drive connection: one page of
/// its allow-list (console-drive-list-paging D3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveListPage {
    /// A refresh token is stored.
    pub connected: bool,
    /// Entries in the whole allow-list.
    pub total: u64,
    /// Entries matching the filter.
    pub matched: u64,
    /// The page shown, 1-based, within `1..=pages`.
    pub page: u64,
    /// At least 1.
    pub pages: u64,
    /// The page's entries, at most [`CONSOLE_PAGE_SIZE`].
    pub files: Vec<agents_store::DriveFile>,
}

/// Validity time of console links: the browser follows them at once.
const CONSOLE_LINK_TTL: std::time::Duration = std::time::Duration::from_secs(300);

/// Google Drive operations for the console and the platform. Cheap to clone.
#[derive(Clone)]
pub struct DriveService {
    inner: Arc<Inner>,
}

impl DriveService {
    pub(crate) fn new(inner: Arc<Inner>) -> Self {
        Self { inner }
    }

    /// Signed, time-limited link that starts the OAuth flow for `agent`.
    /// Send it to `discord_user_id` only (ephemeral reply).
    pub async fn connect_link(
        &self,
        agent: &AgentSpec,
        discord_user_id: &str,
    ) -> Result<Url, DriveError> {
        self.ensure_enabled(agent)?;
        self.agent_store(agent).await?;
        Ok(self.link(agent, discord_user_id, PURPOSE_CONNECT, CONNECT_PATH))
    }

    /// Signed, time-limited link that opens the Picker for an already
    /// connected `agent`, to add more files.
    pub async fn pick_link(
        &self,
        agent: &AgentSpec,
        discord_user_id: &str,
    ) -> Result<Url, DriveError> {
        self.ensure_enabled(agent)?;
        if !self
            .agent_store(agent)
            .await?
            .has_drive_credential()
            .await
            .map_err(|e| DriveError::Internal(e.to_string()))?
        {
            return Err(DriveError::NotConnected(agent.id.clone()));
        }
        Ok(self.link(agent, discord_user_id, PURPOSE_PICK, PICKER_PATH))
    }

    /// Delete `agent`'s credential and allow-list, then revoke the token at
    /// Google. Deletion happens even if the credential cannot be decrypted
    /// or revocation fails.
    pub async fn disconnect(&self, agent: &AgentSpec) -> Result<Disconnected, DriveError> {
        let inner = &self.inner;
        let store = match self.agent_store(agent).await {
            Ok(s) => s,
            // Nothing stored for an agent that no longer exists.
            Err(DriveError::NotFound(_)) => {
                return Ok(Disconnected {
                    had_credential: false,
                    revocation: Ok(()),
                });
            }
            Err(e) => return Err(e),
        };
        let refresh_token = match store.drive_credential(&inner.settings.master_key).await {
            Ok(c) => c.map(|c| c.refresh_token),
            Err(e) => {
                tracing::warn!(agent = %agent.id, error = %e, "cannot read Drive credential before disconnect");
                None
            }
        };
        let had_credential = store
            .disconnect_drive()
            .await
            .map_err(|e| DriveError::Internal(e.to_string()))?;
        inner.tokens.invalidate(&store).await;

        let revocation = match refresh_token {
            Some(token) => inner.oauth.revoke(&token).await.map_err(|e| {
                tracing::warn!(agent = %agent.id, error = %e, "Google token revocation failed");
                e.to_string()
            }),
            None if had_credential => {
                Err("the stored token could not be read, so it was not revoked at Google".into())
            }
            None => Ok(()),
        };
        Ok(Disconnected {
            had_credential,
            revocation,
        })
    }

    /// Signed link (purpose `gdrive-connect`, 5 minutes) a console member's
    /// browser follows to connect `agent`; the flow (OAuth, then the Picker)
    /// returns to `return_to` (connectors-to-console D2, D3). The connector
    /// must already be enabled.
    pub async fn console_connect_link(
        &self,
        agent: &AgentSpec,
        discord_user_id: &str,
        return_to: &str,
    ) -> Result<Url, DriveError> {
        self.ensure_enabled(agent)?;
        self.agent_store(agent).await?;
        self.console_link(
            agent,
            discord_user_id,
            PURPOSE_CONNECT,
            CONNECT_PATH,
            return_to,
        )
    }

    /// Signed link (purpose `gdrive-pick`, 5 minutes) opening the Picker for
    /// a connected `agent` ("Add files" in the console); the Picker links
    /// back to `return_to`.
    pub async fn console_pick_link(
        &self,
        agent: &AgentSpec,
        discord_user_id: &str,
        return_to: &str,
    ) -> Result<Url, DriveError> {
        self.ensure_enabled(agent)?;
        if !self
            .agent_store(agent)
            .await?
            .has_drive_credential()
            .await
            .map_err(|e| DriveError::Internal(e.to_string()))?
        {
            return Err(DriveError::NotConnected(agent.id.clone()));
        }
        self.console_link(agent, discord_user_id, PURPOSE_PICK, PICKER_PATH, return_to)
    }

    /// Connection state and one page of the allow-list for the console (no
    /// Google request). `page` is clamped to the pages there are, so a page
    /// emptied by a removal shows the last one left
    /// (console-drive-list-paging D3).
    pub async fn list_page(
        &self,
        agent: &AgentSpec,
        filter: &DriveFileFilter,
        sort: DriveSort,
        page: u64,
    ) -> Result<DriveListPage, DriveError> {
        let store = match self.agent_store(agent).await {
            Ok(s) => s,
            Err(DriveError::NotFound(_)) => {
                return Ok(DriveListPage {
                    connected: false,
                    total: 0,
                    matched: 0,
                    page: 1,
                    pages: 1,
                    files: Vec::new(),
                });
            }
            Err(e) => return Err(e),
        };
        let internal = |e: agents_store::StoreError| DriveError::Internal(e.to_string());
        let total = store
            .count_drive_files(&DriveFileFilter::default())
            .await
            .map_err(internal)?;
        let matched = if *filter == DriveFileFilter::default() {
            total
        } else {
            store.count_drive_files(filter).await.map_err(internal)?
        };
        let size = u64::from(CONSOLE_PAGE_SIZE);
        let pages = matched.div_ceil(size).max(1);
        let page = page.clamp(1, pages);
        let files = store
            .query_drive_files(&DriveFileQuery {
                filter: filter.clone(),
                sort,
                limit: CONSOLE_PAGE_SIZE,
                offset: (page - 1) * size,
            })
            .await
            .map_err(internal)?;
        Ok(DriveListPage {
            connected: store.has_drive_credential().await.map_err(internal)?,
            total,
            matched,
            page,
            pages,
            files,
        })
    }

    /// Removes `file_ids` from `agent`'s allow-list only: the files stay in
    /// the user's Drive (connectors-to-console D5). Ids that are not in the
    /// list are ignored. Returns how many entries were removed.
    pub async fn remove_files(
        &self,
        agent: &AgentSpec,
        file_ids: &[String],
    ) -> Result<u64, DriveError> {
        let store = self.agent_store(agent).await?;
        let removed = store
            .remove_drive_files(file_ids)
            .await
            .map_err(|e| DriveError::Internal(e.to_string()))?;
        if removed > 0 {
            tracing::info!(agent = %agent.id, removed, "Drive files removed from the allow-list");
        }
        Ok(removed)
    }

    fn console_link(
        &self,
        agent: &AgentSpec,
        user: &str,
        purpose: &str,
        path: &str,
        return_to: &str,
    ) -> Result<Url, DriveError> {
        if !signed_link::valid_return_path(return_to) {
            return Err(DriveError::Internal("invalid return path".into()));
        }
        let s = &self.inner.settings;
        let payload = LinkPayload::new(
            agent.tenant_id,
            agent.key,
            user,
            purpose,
            SystemTime::now(),
            CONSOLE_LINK_TTL,
        )
        .returning_to(return_to);
        let mut url = s.public(path);
        url.query_pairs_mut()
            .append_pair("t", &signed_link::sign(&payload, s.link_key()));
        Ok(url)
    }

    fn ensure_enabled(&self, agent: &AgentSpec) -> Result<(), DriveError> {
        if agent.has_connector(CONNECTOR_ID) {
            Ok(())
        } else {
            Err(DriveError::NotEnabled(agent.id.clone()))
        }
    }

    /// `agent`'s own store, resolved through its tenant.
    async fn agent_store(&self, agent: &AgentSpec) -> Result<agents_store::AgentStore, DriveError> {
        self.inner
            .agent_store(agent.tenant_id, agent.key)
            .await
            .map_err(|e| DriveError::Internal(e.to_string()))?
            .ok_or_else(|| DriveError::NotFound(agent.id.clone()))
    }

    fn link(&self, agent: &AgentSpec, user: &str, purpose: &str, path: &str) -> Url {
        let s = &self.inner.settings;
        let payload = LinkPayload::new(
            agent.tenant_id,
            agent.key,
            user,
            purpose,
            SystemTime::now(),
            s.link_ttl,
        );
        let mut url = s.public(path);
        url.query_pairs_mut()
            .append_pair("t", &signed_link::sign(&payload, s.link_key()));
        url
    }
}
