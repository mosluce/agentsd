//! Link sharing of files the agent creates (gdrive-share-link D1-D3): the
//! "anyone with the link can view" permission, the per-agent default, and
//! how the sharing state is reported in tool results.

use agents_core::AgentSpec;
use agents_core::connector::ToolError;
use agents_store::{AgentStore, DriveFileSource};
use serde_json::{Value, json};

use crate::connector::{GdriveConnector, is_folder, store_error};
use crate::drive_api::SharingError;

/// `https://drive.google.com/file/d/<id>/view`: opens every file type
/// (Google files redirect to their editor), so no `webViewLink` request is
/// needed (gdrive-share-link D3).
pub fn drive_link(file_id: &str) -> String {
    format!("https://drive.google.com/file/d/{file_id}/view")
}

/// Why setting link sharing failed (gdrive-share-link D2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SharingFailure {
    /// The Google Workspace organization does not allow sharing by link
    /// (or outside the organization).
    OrgPolicy,
    /// Anything else: rate limits, network errors, other Google errors.
    Other,
}

/// The link sharing of a file as set by the platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkSharing {
    /// "Anyone with the link can view" (not discoverable).
    AnyoneWithLink,
    /// Not shared by link; `reason` is set when sharing was attempted and
    /// failed.
    Private { reason: Option<SharingFailure> },
}

/// Note for a file that is not shared by link.
const PRIVATE_NOTE: &str = "Not shared by link: only the Google account that authorized Google \
     Drive for this agent and people the file is shared with can open this link.";
const ORG_POLICY_NOTE: &str = "Not shared by link: the organization's sharing policy (Google \
     Workspace) does not allow sharing this file by link, so only the Google account that \
     authorized Google Drive for this agent and people the file is shared with can open this \
     link. A Google Workspace admin of the organization has to allow link sharing to change \
     this.";
const OTHER_FAILURE_NOTE: &str = "Not shared by link: setting link sharing failed at Google \
     Drive, so only the Google account that authorized Google Drive for this agent and people \
     the file is shared with can open this link. Sharing it can be tried again later.";

impl LinkSharing {
    /// The recorded state of an allow-list entry (`drive_files.link_shared`).
    pub fn recorded(link_shared: bool) -> Self {
        if link_shared {
            Self::AnyoneWithLink
        } else {
            Self::Private { reason: None }
        }
    }

    pub fn is_shared(self) -> bool {
        matches!(self, Self::AnyoneWithLink)
    }

    /// `sharing` value in tool results: `anyone_with_link` or `private`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AnyoneWithLink => "anyone_with_link",
            Self::Private { .. } => "private",
        }
    }

    /// `sharing_note` for a private file: who can open the link, and why
    /// sharing failed when it was attempted.
    pub fn note(self) -> Option<&'static str> {
        match self {
            Self::AnyoneWithLink => None,
            Self::Private { reason: None } => Some(PRIVATE_NOTE),
            Self::Private {
                reason: Some(SharingFailure::OrgPolicy),
            } => Some(ORG_POLICY_NOTE),
            Self::Private {
                reason: Some(SharingFailure::Other),
            } => Some(OTHER_FAILURE_NOTE),
        }
    }

    /// Adds `sharing` (and `sharing_note` when private) to a JSON object.
    pub fn add_to(self, obj: &mut Value) {
        obj["sharing"] = json!(self.as_str());
        if let Some(note) = self.note() {
            obj["sharing_note"] = json!(note);
        }
    }
}

/// A file as reported by link sharing results: `{ id, name, mime_type,
/// link, sharing, sharing_note? }` (gdrive-share-link D3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedFile {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    /// See [`drive_link`].
    pub link: String,
    pub sharing: LinkSharing,
}

impl SharedFile {
    pub fn to_json(&self) -> Value {
        let mut v = json!({
            "id": self.id,
            "name": self.name,
            "mime_type": self.mime_type,
            "link": self.link,
        });
        self.sharing.add_to(&mut v);
        v
    }
}

impl GdriveConnector {
    /// Whether `spec`'s new files are shared by link by default (on unless
    /// turned off; a missing agent or a store error counts as off, so a
    /// file is never shared without a readable setting).
    async fn link_sharing_default(&self, spec: &AgentSpec) -> bool {
        match self
            .inner()
            .store
            .tenant(spec.tenant_id)
            .drive_link_sharing_default(spec.key)
            .await
        {
            Ok(v) => v.unwrap_or(false),
            Err(e) => {
                tracing::error!(error = %e, agent = %spec.id, "cannot read Drive link sharing default");
                false
            }
        }
    }

    /// Shares a file the agent just created by link when the agent's
    /// default is on (gdrive-share-link D2). Called after `add_drive_file`,
    /// never for folders nor replaced files; a failure never fails the
    /// creation, and `link_shared` is only recorded on success. Not written
    /// to the security log (D6): only a `tracing::info!` per file.
    pub(crate) async fn apply_default_sharing(
        &self,
        spec: &AgentSpec,
        agent: &AgentStore,
        file_id: &str,
    ) -> LinkSharing {
        if !self.link_sharing_default(spec).await {
            return LinkSharing::Private { reason: None };
        }
        match self.inner().share_anyone_reader(agent, file_id).await {
            Ok(()) => {
                if let Err(e) = agent.set_drive_file_link_shared(file_id, true).await {
                    tracing::error!(error = %e, agent = %spec.id, file_id, "cannot record Drive link sharing");
                }
                tracing::info!(agent = %spec.id, file_id, result = "shared", "Drive default link sharing");
                LinkSharing::AnyoneWithLink
            }
            Err(e) => {
                tracing::info!(
                    agent = %spec.id,
                    file_id,
                    result = "failed",
                    reason = ?e.kind,
                    error = %e.detail,
                    "Drive default link sharing"
                );
                LinkSharing::Private {
                    reason: Some(e.kind),
                }
            }
        }
    }

    /// Shares (`shared = true`) or unshares a file of `spec`'s allow-list
    /// by link (gdrive-share-link D5), for the chat tool in agentsd. Only
    /// files the agent created and that are not folders qualify; anything
    /// else (a picked file, a folder, a file outside the allow-list) is
    /// `InvalidArguments` without any Google request.
    ///
    /// Sharing that fails at Google returns `Ok` with `sharing` private and
    /// the failure reason, so the result can say why (spec "共用失敗不影響建
    /// 立檔案"); the caller tells success by `sharing.is_shared() == shared`.
    /// Unsharing that fails returns an error (the file may still be shared).
    /// `link_shared` is updated on success only.
    pub async fn set_link_sharing(
        &self,
        spec: &AgentSpec,
        file_id: &str,
        shared: bool,
    ) -> Result<SharedFile, ToolError> {
        let agent = self.connected_store(spec).await?;
        let entry = agent.drive_file(file_id).await.map_err(store_error)?;
        let entry = match entry {
            None => {
                return Err(ToolError::InvalidArguments(format!(
                    "file `{file_id}` is not in this agent's accessible files; only files this \
                     agent created can be shared or unshared by link"
                )));
            }
            Some(e) if e.source != DriveFileSource::Created => {
                return Err(ToolError::InvalidArguments(format!(
                    "`{file_id}` was picked by a user; only files this agent created can be \
                     shared or unshared by link, the sharing of picked files is managed by \
                     their owner in Google Drive"
                )));
            }
            Some(e) if is_folder(&e.mime_type) => {
                return Err(ToolError::InvalidArguments(format!(
                    "`{file_id}` is a folder; folders cannot be shared by link, only files \
                     this agent created"
                )));
            }
            Some(e) => e,
        };
        let file = |sharing| SharedFile {
            id: entry.file_id.clone(),
            name: entry.name.clone(),
            mime_type: entry.mime_type.clone(),
            link: drive_link(&entry.file_id),
            sharing,
        };
        if shared {
            match self.inner().share_anyone_reader(&agent, file_id).await {
                Ok(()) => {
                    agent
                        .set_drive_file_link_shared(file_id, true)
                        .await
                        .map_err(store_error)?;
                    Ok(file(LinkSharing::AnyoneWithLink))
                }
                Err(SharingError { kind, detail }) => {
                    tracing::info!(agent = %spec.id, file_id, reason = ?kind, error = %detail, "Drive link sharing failed");
                    Ok(file(LinkSharing::Private { reason: Some(kind) }))
                }
            }
        } else {
            match self.inner().unshare_anyone(&agent, file_id).await {
                Ok(()) => {
                    agent
                        .set_drive_file_link_shared(file_id, false)
                        .await
                        .map_err(store_error)?;
                    Ok(file(LinkSharing::Private { reason: None }))
                }
                Err(SharingError { kind, detail }) => {
                    tracing::info!(agent = %spec.id, file_id, reason = ?kind, error = %detail, "Drive link unsharing failed");
                    Err(ToolError::Other(format!(
                        "removing link sharing of `{file_id}` failed at Google Drive ({detail}); \
                         the file may still be shared by link"
                    )))
                }
            }
        }
    }
}
