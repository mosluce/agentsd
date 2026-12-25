//! Connector adapters expose tools to agents (as platform tools of the agent
//! loop). Tool calls are always scoped to one agent; credentials stay in
//! the platform process.

use async_trait::async_trait;
use serde_json::Value;

use crate::AgentId;

#[derive(Debug, Clone, PartialEq)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    /// JSON Schema for the tool's arguments.
    pub input_schema: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolResult {
    /// Text content returned to the model.
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ToolError {
    /// The agent has not connected this connector (or it was revoked).
    #[error("not authorized: {0}")]
    NotAuthorized(String),
    /// The target resource is not in the agent's allow-list.
    #[error("resource not authorized: {0}")]
    ResourceNotAuthorized(String),
    #[error("unknown tool: {0}")]
    UnknownTool(String),
    #[error("invalid arguments: {0}")]
    InvalidArguments(String),
    #[error("{0}")]
    Other(String),
}

#[async_trait]
pub trait ConnectorAdapter: Send + Sync {
    /// Connector id used in agent configuration e.g. `gdrive`.
    fn id(&self) -> &'static str;

    fn tools(&self) -> Vec<ToolDef>;

    async fn call_tool(
        &self,
        agent: &AgentId,
        tool: &str,
        args: Value,
    ) -> Result<ToolResult, ToolError>;
}

/// What a user has to do on the agent's "Google services" console page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoogleSetting {
    /// Connect Google Drive (and then choose files).
    ConnectDrive,
    /// Reconnect Google Drive after the authorization was revoked/expired.
    ReconnectDrive,
    /// Add a file to the agent's Drive allow-list.
    AddDriveFiles,
    /// Connect Google Calendar.
    ConnectCalendar,
    /// Reconnect Google Calendar (revoked, expired or calendar gone).
    ReconnectCalendar,
}

/// The console tab name in every console language, as the console search
/// matches it (connectors-to-console D7). Keep in sync with the
/// `agents-tab-google` message in `crates/web/locales/*/console.ftl`.
pub const GOOGLE_SETTINGS_NAMES: [&str; 3] = ["Google services", "Google 服務", "Google サービス"];

/// One English sentence telling the user how to reach a Google setting of
/// `agent_name`: through the console search, never with a URL or a slash
/// command (connectors-to-console D7). Used by the system prompt and by
/// the Google connectors' tool errors, so the wording stays the same.
pub fn console_setting_hint(agent_name: &str, setting: GoogleSetting) -> String {
    let what = match setting {
        GoogleSetting::ConnectDrive => {
            "connect Google Drive there and choose the files you may use"
        }
        GoogleSetting::ReconnectDrive => "connect Google Drive there again",
        GoogleSetting::AddDriveFiles => "add the file there with \"Add files\"",
        GoogleSetting::ConnectCalendar => "connect Google Calendar there",
        GoogleSetting::ReconnectCalendar => "connect Google Calendar there again",
    };
    let [en, zh, ja] = GOOGLE_SETTINGS_NAMES;
    format!(
        "ask a member of this workspace to open the web console, search for \"{agent_name} {en}\" \
         (Ctrl+K or ⌘K opens the search; \"{agent_name} {zh}\" and \"{agent_name} {ja}\" work too) \
         and {what}"
    )
}

/// A GitHub setting of an agent, reached through the console's "GitHub"
/// tab (github-connector D9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GithubSetting {
    /// Connect GitHub.
    Connect,
    /// Connect GitHub again (authorization revoked or expired, App
    /// uninstalled).
    Reconnect,
}

/// The console tab name; the same in every console language.
pub const GITHUB_SETTINGS_NAME: &str = "GitHub";

/// One English sentence telling the user how to reach a GitHub setting of
/// `agent_name`: through the console search, never with a URL or a slash
/// command (same wording as [`console_setting_hint`]).
pub fn github_setting_hint(agent_name: &str, setting: GithubSetting) -> String {
    let what = match setting {
        GithubSetting::Connect => "connect GitHub there",
        GithubSetting::Reconnect => "connect GitHub there again",
    };
    format!(
        "ask a member of this workspace to open the web console, search for \
         \"{agent_name} {GITHUB_SETTINGS_NAME}\" (Ctrl+K or ⌘K opens the search) and {what}"
    )
}

#[cfg(test)]
mod hint_tests {
    use super::*;

    #[test]
    fn hint_names_the_agent_and_the_setting_without_urls_or_commands() {
        for s in [
            GoogleSetting::ConnectDrive,
            GoogleSetting::ReconnectDrive,
            GoogleSetting::AddDriveFiles,
            GoogleSetting::ConnectCalendar,
            GoogleSetting::ReconnectCalendar,
        ] {
            let h = console_setting_hint("行銷助理", s);
            assert!(h.contains("\"行銷助理 Google services\""), "{h}");
            assert!(h.contains("行銷助理 Google 服務"), "{h}");
            assert!(!h.contains("http") && !h.contains("://"), "{h}");
            assert!(!h.contains("/drive") && !h.contains("/calendar"), "{h}");
        }
        assert!(console_setting_hint("A", GoogleSetting::AddDriveFiles).contains("Add files"));
        for s in [GithubSetting::Connect, GithubSetting::Reconnect] {
            let h = github_setting_hint("行銷助理", s);
            assert!(h.contains("\"行銷助理 GitHub\""), "{h}");
            assert!(!h.contains("http") && !h.contains("://"), "{h}");
            assert!(!h.contains(" /"), "{h}");
        }
        assert!(github_setting_hint("A", GithubSetting::Reconnect).contains("again"));
        assert!(
            console_setting_hint("A", GoogleSetting::ConnectCalendar).contains("Google Calendar")
        );
    }
}
