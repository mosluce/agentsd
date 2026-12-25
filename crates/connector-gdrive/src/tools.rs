//! The `gdrive_*` platform tools for the agent loop.
//!
//! Google requests run in the platform process (never in the agent's
//! sandbox) and reuse the connector logic: strictly the calling agent's
//! allow-list and credential. Failures are returned as `is_error` tool
//! results with safe messages; Google credentials never appear in them.
//!
//! `download_file` and `upload_file` also move the file's bytes into or out
//! of the workspace. That part runs as a script inside the agent's sandbox
//! ([`agents_core::workspace_file`]), so symlinks are resolved in the
//! container and the platform host's files are never read or written
//! (gdrive-binary-files D1).

use std::sync::Arc;

use agents_core::connector::{ToolDef, ToolError};
use agents_core::tool::{Tool, ToolCategory, ToolContext, ToolFatal, ToolOutput};
use agents_core::workspace_file;
use async_trait::async_trait;
use serde_json::{Value, json};

use crate::connector::{DownloadArgs, GdriveConnector, UploadArgs, parse};

/// Tool name prefix, to tell the tools apart from sandbox tools.
const PREFIX: &str = "gdrive_";
const SUFFIXES: [&str; 9] = [
    "list_files",
    "describe_file",
    "read_file",
    "create_file",
    "update_file",
    "edit_file",
    "rename_file",
    "download_file",
    "upload_file",
];
const DOWNLOAD: &str = "download_file";
const UPLOAD: &str = "upload_file";

/// One Drive tool, backed by the shared [`GdriveConnector`].
struct GdriveTool {
    connector: Arc<GdriveConnector>,
    /// Connector-side tool name (`list_files`, ...).
    inner_name: &'static str,
    name: String,
    def: ToolDef,
}

/// The Drive tools, in a stable order.
pub(crate) fn tools(connector: Arc<GdriveConnector>) -> Vec<Arc<dyn Tool>> {
    let defs = connector.tools();
    SUFFIXES
        .iter()
        .map(|suffix| {
            let def = defs
                .iter()
                .find(|d| d.name == *suffix)
                .expect("connector defines every Drive tool")
                .clone();
            Arc::new(GdriveTool {
                connector: connector.clone(),
                inner_name: suffix,
                name: format!("{PREFIX}{suffix}"),
                def,
            }) as Arc<dyn Tool>
        })
        .collect()
}

/// Cut `text` to at most `max` bytes on a char boundary and say so.
fn truncate(text: String, max: usize) -> String {
    if text.len() <= max {
        return text;
    }
    let note = format!("\n[truncated: output exceeded {max} bytes]");
    let keep = max.saturating_sub(note.len());
    let mut end = keep.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{note}", &text[..end])
}

fn error_message(e: &ToolError) -> String {
    match e {
        ToolError::NotAuthorized(m) => format!("Google Drive is not available: {m}"),
        ToolError::ResourceNotAuthorized(m) => format!("file not authorized: {m}"),
        ToolError::UnknownTool(t) => format!("unknown tool: {t}"),
        ToolError::InvalidArguments(m) => format!("invalid arguments: {m}"),
        ToolError::Other(m) => m.clone(),
    }
}

#[async_trait]
impl Tool for GdriveTool {
    fn category(&self) -> ToolCategory {
        ToolCategory::GoogleDrive
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn definition(&self) -> Value {
        serde_json::json!({
            "name": self.name,
            "description": self.def.description,
            "input_schema": self.def.input_schema,
        })
    }

    /// The transfer tools touch the workspace, so they run in order with the
    /// other sandbox tools (a `bash` that writes a file, then its upload);
    /// the rest run concurrently (D3).
    fn uses_sandbox(&self) -> bool {
        matches!(self.inner_name, DOWNLOAD | UPLOAD)
    }

    async fn call(&self, ctx: &ToolContext<'_>, input: Value) -> Result<ToolOutput, ToolFatal> {
        let result = match self.inner_name {
            DOWNLOAD => self.download(ctx, input).await?,
            UPLOAD => self.upload(ctx, input).await?,
            name => self
                .connector
                .call_tool(ctx.agent, name, input)
                .await
                .map(|r| r.text)
                .map_err(|e| error_message(&e)),
        };
        Ok(match result {
            Ok(text) => ToolOutput::ok(truncate(text, ctx.max_result_bytes)),
            Err(msg) => ToolOutput::error(truncate(msg, ctx.max_result_bytes)),
        })
    }
}

/// Outcome of a transfer tool: the result text or the error message.
type Transfer = Result<String, String>;

impl GdriveTool {
    /// Path checked lexically first, so a bad path never reaches Google nor
    /// starts the sandbox; then download and write through the sandbox.
    async fn download(&self, ctx: &ToolContext<'_>, input: Value) -> Result<Transfer, ToolFatal> {
        let args: DownloadArgs = match parse(input) {
            Ok(a) => a,
            Err(e) => return Ok(Err(error_message(&e))),
        };
        if let Some(path) = args.path.as_deref()
            && let Err(msg) = workspace_file::check_path(path, "path")
        {
            return Ok(Err(msg));
        }
        let download = match self.connector.download(ctx.agent, args).await {
            Ok(d) => d,
            Err(e) => return Ok(Err(error_message(&e))),
        };
        let size = download.bytes.len();
        let saved = match workspace_file::write_bytes(ctx, &download.path, download.bytes).await? {
            Ok(p) => p,
            Err(out) => return Ok(Err(out.content)),
        };
        let meta = &download.meta;
        Ok(Ok(pretty(&json!({
            "saved_to": saved,
            "bytes": size,
            "file": { "id": meta.id, "name": meta.name, "mime_type": meta.mime_type },
            "exported_as": download.exported_as,
        }))))
    }

    /// Path checked lexically and the Drive side checked locally first, so
    /// a refused upload never reads the workspace; then read through the
    /// sandbox and upload.
    async fn upload(&self, ctx: &ToolContext<'_>, input: Value) -> Result<Transfer, ToolFatal> {
        let args: UploadArgs = match parse(input) {
            Ok(a) => a,
            Err(e) => return Ok(Err(error_message(&e))),
        };
        if let Err(msg) = workspace_file::check_path(&args.path, "path") {
            return Ok(Err(msg));
        }
        let path = args.path.clone();
        let plan = match self.connector.prepare_upload(ctx.agent, args).await {
            Ok(p) => p,
            Err(e) => return Ok(Err(error_message(&e))),
        };
        let cap = self.connector.max_file_bytes();
        let bytes = match workspace_file::read_bytes(ctx, &path, cap).await? {
            Ok(b) => b,
            Err(out) => return Ok(Err(out.content)),
        };
        Ok(self
            .connector
            .finish_upload(plan, bytes)
            .await
            .map(|r| r.text)
            .map_err(|e| error_message(&e)))
    }
}

fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).expect("JSON values serialize")
}

#[cfg(test)]
mod tests {
    use super::truncate;

    #[test]
    fn truncation_respects_char_boundaries_and_cap() {
        let s = "é".repeat(100);
        let t = truncate(s, 80);
        assert!(t.len() <= 80);
        assert!(t.contains("[truncated"));
        assert_eq!(truncate("short".into(), 80), "short");
    }
}
