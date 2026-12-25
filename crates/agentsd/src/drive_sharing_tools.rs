//! `gdrive_set_link_sharing`: shares or unshares, by link, a Google Drive
//! file the agent created (gdrive-share-link D5).
//!
//! The tool lives here rather than in `connector-gdrive` because the
//! security log needs who asked, and only a chat run's [`ChatOrigin`] knows
//! that. It is built per chat run of an agent that enables the Drive
//! connector ([`crate::runner::AgentRunner::tools_for`]); scheduled runs do
//! not get it. The connector does the checks and the Google calls
//! ([`GdriveConnector::set_link_sharing`]): only files of the agent's
//! allow-list that it created and that are not folders, otherwise an error
//! without any Google request.
//!
//! Anyone in the conversation may use it, guests of a LINE group included:
//! default sharing already gives the link to everyone there, and unsharing
//! only narrows access (D5). The requester is resolved only for the record
//! ([`resolve_chat_identity`]): a member by their user id, anyone else by
//! the channel user id (e.g. `line:<LINE user id>`). A successful change is
//! written to the security log (D6: actor, tenant, agent, file id, channel
//! kind; never the message text); a failed one writes nothing.

use std::sync::Arc;

use agents_connector_gdrive::{GdriveConnector, SharedFile};
use agents_core::connector::ToolError;
use agents_core::tool::{Tool, ToolCategory, ToolContext, ToolFatal, ToolOutput};
use agents_store::{NewSecurityEvent, SecurityLog, SkillChangeActor, SkillChatSource, Store};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::schedule_tools::ChatOrigin;
use crate::skill_tools::{ChatActor, resolve_chat_identity};

/// Name of the tool sharing or unsharing a Drive file by link.
pub const GDRIVE_SET_LINK_SHARING: &str = "gdrive_set_link_sharing";

/// What `gdrive_set_link_sharing` needs: the platform's Drive connector, the
/// store (membership lookups) and the security log.
#[derive(Clone)]
pub struct DriveSharingTooling {
    connector: Arc<GdriveConnector>,
    store: Store,
    security_log: SecurityLog,
}

impl DriveSharingTooling {
    pub fn new(connector: Arc<GdriveConnector>, store: Store) -> Self {
        let security_log = SecurityLog::new(&store);
        Self {
            connector,
            store,
            security_log,
        }
    }

    /// `gdrive_set_link_sharing` of one chat run started by `origin`.
    pub fn tool(&self, origin: &ChatOrigin) -> Arc<dyn Tool> {
        Arc::new(SetLinkSharingTool {
            tooling: self.clone(),
            origin: origin.clone(),
        })
    }
}

/// `gdrive_set_link_sharing` of one chat run.
struct SetLinkSharingTool {
    tooling: DriveSharingTooling,
    origin: ChatOrigin,
}

/// Input of `gdrive_set_link_sharing`. No requester or agent fields: those
/// come from the run.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    file_id: String,
    shared: bool,
}

/// The same wording as the other `gdrive_*` tools' errors.
fn error_message(e: &ToolError) -> String {
    match e {
        ToolError::NotAuthorized(m) => format!("Google Drive is not available: {m}"),
        ToolError::ResourceNotAuthorized(m) => format!("file not authorized: {m}"),
        ToolError::UnknownTool(t) => format!("unknown tool: {t}"),
        ToolError::InvalidArguments(m) => format!("invalid arguments: {m}"),
        ToolError::Other(m) => m.clone(),
    }
}

impl SetLinkSharingTool {
    fn definition_static() -> Value {
        json!({
            "name": GDRIVE_SET_LINK_SHARING,
            "description": "Share a Google Drive file you created by link (anyone with the link can view; it cannot be found by search, nobody can edit or comment) or stop sharing it by link. \
                Files you create are already shared by link when this agent's default sharing setting is on (the results of gdrive_create_file, gdrive_upload_file and gdrive_list_files say `sharing`); use this tool to change one file afterwards, e.g. when someone asks to make a file private or to share one that is private. \
                Only files you created qualify: files picked by a user cannot be changed (their owner manages their sharing in Google Drive), and folders cannot be shared. \
                Unsharing removes only the \"anyone with the link\" access; people the file was shared with directly keep access.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "file_id": {
                        "type": "string",
                        "description": "Id of a file you created, as listed by gdrive_list_files."
                    },
                    "shared": {
                        "type": "boolean",
                        "description": "true: anyone with the link can view. false: stop sharing by link."
                    }
                },
                "required": ["file_id", "shared"],
                "additionalProperties": false
            }
        })
    }

    /// The requester as recorded in the security log: a member with their
    /// role, or a guest by channel user id. Never a refusal.
    async fn actor(&self, ctx: &ToolContext<'_>) -> SkillChangeActor {
        let o = &self.origin;
        // Channel kind and conversation only: the message text is never
        // kept for Drive sharing events (D6).
        let source = SkillChatSource {
            channel_kind: o.channel_kind.clone(),
            guild_id: o.guild_id.clone(),
            channel_id: Some(o.channel_id.clone()),
            thread_id: Some(o.thread_id.clone()),
            run_id: ctx.run_id.to_string(),
            source_excerpt: None,
        };
        match resolve_chat_identity(&self.tooling.store, ctx.agent.tenant_id, o).await {
            ChatActor::Member(m) => {
                SkillChangeActor::chat(m.user_id, o.requester_name.clone(), m.role, source)
            }
            ChatActor::Guest { id } => {
                SkillChangeActor::chat_guest(id, o.requester_name.clone(), source)
            }
        }
    }

    /// Records a successful change.
    async fn changed(&self, ctx: &ToolContext<'_>, file: &SharedFile, shared: bool) {
        let actor = self.actor(ctx).await;
        tracing::info!(agent = %ctx.agent.id, run = %ctx.run_id, file_id = %file.id, shared, channel = %self.origin.channel_kind, "Drive link sharing changed in chat");
        self.tooling
            .security_log
            .record_now(
                NewSecurityEvent::drive_file_link_sharing(
                    shared,
                    ctx.agent.id.as_str(),
                    &file.id,
                    &actor,
                )
                .tenant(ctx.agent.tenant_id),
            )
            .await;
    }
}

#[async_trait]
impl Tool for SetLinkSharingTool {
    fn category(&self) -> ToolCategory {
        ToolCategory::GoogleDrive
    }

    fn name(&self) -> &str {
        GDRIVE_SET_LINK_SHARING
    }

    fn definition(&self) -> Value {
        Self::definition_static()
    }

    async fn call(&self, ctx: &ToolContext<'_>, input: Value) -> Result<ToolOutput, ToolFatal> {
        let input: Input = match serde_json::from_value(input) {
            Ok(i) => i,
            Err(e) => return Ok(ToolOutput::error(format!("invalid arguments: {e}"))),
        };
        let file = match self
            .tooling
            .connector
            .set_link_sharing(ctx.agent, &input.file_id, input.shared)
            .await
        {
            Ok(file) => file,
            Err(e) => return Ok(ToolOutput::error(error_message(&e))),
        };
        if file.sharing.is_shared() != input.shared {
            // Sharing failed at Google; the result says why (org policy or
            // other) and nothing is recorded.
            let note = file
                .sharing
                .note()
                .unwrap_or("link sharing was not changed");
            return Ok(ToolOutput::error(format!(
                "the file was not shared by link. {note}\n{}",
                file.to_json()
            )));
        }
        self.changed(ctx, &file, input.shared).await;
        Ok(ToolOutput::ok(file.to_json().to_string()))
    }
}
