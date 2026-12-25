//! Public upload API for other platform tools (image-generation design D5):
//! the same checks and placement rules as the `upload_file` tool, split so a
//! caller can do the local checks before an expensive step (e.g. calling an
//! image model) and upload afterwards.

use agents_core::AgentSpec;
use agents_core::connector::ToolError;

use crate::connector::{GdriveConnector, UploadPlan};
use crate::sharing::{LinkSharing, drive_link};

/// Where and as what a new file is created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadTarget {
    /// File name in Drive (1..=MAX_NAME_LEN bytes).
    pub name: String,
    /// The file's type, e.g. `image/png` (never a Google Apps type).
    pub mime_type: String,
    /// A folder in the agent's allow-list; `None` = My Drive root.
    pub folder_id: Option<String>,
    /// Relative sub-path under the folder, created level by level.
    pub folder_path: Option<String>,
}

/// The result of [`GdriveConnector::ensure_upload_ready`]: all local checks
/// passed (connection, credential, folder in the allow-list, name).
pub struct PreparedUpload {
    pub(crate) plan: UploadPlan,
}

impl std::fmt::Debug for PreparedUpload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedUpload").finish_non_exhaustive()
    }
}

/// A file created by [`GdriveConnector::upload_prepared`] (added to the
/// agent's allow-list with source "created").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadedFile {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    /// `https://drive.google.com/file/d/<id>/view`.
    pub web_view_link: String,
    /// The folder the file was created in (`(id, name)`), `None` = root.
    pub folder: Option<(String, String)>,
    /// The file's link sharing after the agent's default was applied
    /// (gdrive-share-link D2).
    pub sharing: LinkSharing,
}

impl GdriveConnector {
    /// Local checks only (no Google request): Drive is enabled and connected
    /// for the agent, the target folder is in its allow-list and is a
    /// folder, the name and sub-path are valid. Errors carry the same
    /// console hints as the `upload_file` tool (connect / reconnect Drive).
    pub async fn ensure_upload_ready(
        &self,
        spec: &AgentSpec,
        target: UploadTarget,
    ) -> Result<PreparedUpload, ToolError> {
        let plan = self
            .prepare_new_file(
                spec,
                &target.name,
                &target.mime_type,
                target.folder_id,
                target.folder_path,
            )
            .await?;
        Ok(PreparedUpload { plan })
    }

    /// Creates the sub-folders and the file from `bytes`, and adds both to
    /// the agent's allow-list as created by the agent; the file (never the
    /// folders) is shared by link when the agent's default is on
    /// (gdrive-share-link D2).
    pub async fn upload_prepared(
        &self,
        prepared: PreparedUpload,
        bytes: Vec<u8>,
    ) -> Result<UploadedFile, ToolError> {
        let new = self.finish_new_file(prepared.plan, bytes).await?;
        let file = new.file;
        Ok(UploadedFile {
            web_view_link: drive_link(&file.id),
            id: file.id,
            name: file.name,
            mime_type: file.mime_type,
            folder: new.folder,
            sharing: new.sharing,
        })
    }
}
