//! The `github_*` platform tools for the agent loop (github-connector D6).
//!
//! GitHub requests and git transfers run in the platform process; only
//! the bundle is made (push) or unpacked (clone, fetch) by a script in the
//! agent's sandbox. No credential appears in a tool result.

use std::sync::Arc;

use agents_core::tool::{Tool, ToolCategory, ToolContext, ToolFatal, ToolOutput};
use async_trait::async_trait;
use serde_json::{Value, json};

use crate::scrub::scrub;
use crate::service::{
    CloneArgs, CreateArgs, FetchArgs, MAX_DESCRIPTION_CHARS, NoArgs, PagesArgs, PushArgs, RepoArgs,
    Service, parse,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    CreateRepo,
    ListRepos,
    Push,
    Clone,
    Fetch,
    Pages,
    PagesStatus,
}

const KINDS: [Kind; 7] = [
    Kind::CreateRepo,
    Kind::ListRepos,
    Kind::Push,
    Kind::Clone,
    Kind::Fetch,
    Kind::Pages,
    Kind::PagesStatus,
];

const REPO_PARAM: &str = "One of this agent's repositories, as owner/name (or just name).";

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::CreateRepo => "github_create_repo",
            Self::ListRepos => "github_list_repos",
            Self::Push => "github_push",
            Self::Clone => "github_clone",
            Self::Fetch => "github_fetch",
            Self::Pages => "github_pages",
            Self::PagesStatus => "github_pages_status",
        }
    }

    fn description(self) -> String {
        match self {
            Self::CreateRepo => format!(
                "Create a new, empty GitHub repository for this agent in the connected GitHub \
                 account or organization. Private unless visibility is \"public\". This agent \
                 can only use repositories it created (at most 20). Name: 1-100 letters, \
                 digits, '-', '_' or '.'. Description: at most {MAX_DESCRIPTION_CHARS} \
                 characters."
            ),
            Self::ListRepos => "List the GitHub repositories this agent created, with their \
                                visibility, URL and GitHub Pages site."
                .into(),
            Self::Push => "Push a branch of a git repository in the workspace to one of this \
                           agent's GitHub repositories (the platform does the transfer; no \
                           network access or credentials are needed in the workspace). \
                           Commit first. Without `branch`, the checked-out branch is pushed. \
                           `force: true` overwrites the remote branch."
                .into(),
            Self::Clone => "Clone one of this agent's GitHub repositories into the workspace \
                            (default path /workspace/github/<owner>/<name>; the path must not \
                            exist or be an empty directory). origin is set to the repository's \
                            URL without credentials; use github_push and github_fetch rather \
                            than git push/pull."
                .into(),
            Self::Fetch => "Fetch every branch of one of this agent's GitHub repositories into \
                            refs/remotes/origin/* of an existing git repository in the \
                            workspace. The working tree and the current branch are not \
                            changed; merge or rebase yourself afterwards."
                .into(),
            Self::Pages => "Publish one of this agent's repositories as a static website with \
                            GitHub Pages from a branch and folder (\"/\" or \"/docs\"), or \
                            change the source if Pages is already enabled. The site is public \
                            even if the repository is private. Push the site first."
                .into(),
            Self::PagesStatus => "Show the GitHub Pages status (queued, building, published, \
                                  failed) and site URL of one of this agent's repositories."
                .into(),
        }
    }

    fn schema(self) -> Value {
        let repo = json!({"type": "string", "description": REPO_PARAM});
        let path = |d: &str| json!({"type": "string", "description": d});
        match self {
            Self::CreateRepo => json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "Repository name."},
                    "description": {"type": "string", "description": "Optional short description."},
                    "visibility": {"type": "string", "enum": ["private", "public"],
                                   "description": "Default private."},
                },
                "required": ["name"],
                "additionalProperties": false,
            }),
            Self::ListRepos => json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false,
            }),
            Self::Push => json!({
                "type": "object",
                "properties": {
                    "repo": repo,
                    "path": path("Absolute path of the git repository in /workspace."),
                    "branch": {"type": "string", "description": "Branch to push; default the checked-out branch."},
                    "force": {"type": "boolean", "description": "Overwrite the remote branch. Default false."},
                },
                "required": ["repo", "path"],
                "additionalProperties": false,
            }),
            Self::Clone => json!({
                "type": "object",
                "properties": {
                    "repo": repo,
                    "path": path("Absolute target path in /workspace; default /workspace/github/<owner>/<name>."),
                },
                "required": ["repo"],
                "additionalProperties": false,
            }),
            Self::Fetch => json!({
                "type": "object",
                "properties": {
                    "repo": repo,
                    "path": path("Absolute path of an existing git repository in /workspace."),
                },
                "required": ["repo", "path"],
                "additionalProperties": false,
            }),
            Self::Pages => json!({
                "type": "object",
                "properties": {
                    "repo": repo,
                    "branch": {"type": "string", "description": "Branch with the site."},
                    "folder": {"type": "string", "enum": ["/", "/docs"], "description": "Default \"/\"."},
                },
                "required": ["repo", "branch"],
                "additionalProperties": false,
            }),
            Self::PagesStatus => json!({
                "type": "object",
                "properties": {"repo": repo},
                "required": ["repo"],
                "additionalProperties": false,
            }),
        }
    }
}

struct GithubTool {
    service: Arc<Service>,
    kind: Kind,
    definition: Value,
}

pub(crate) fn tools(service: Arc<Service>) -> Vec<Arc<dyn Tool>> {
    KINDS
        .iter()
        .map(|&kind| {
            Arc::new(GithubTool {
                service: service.clone(),
                kind,
                definition: json!({
                    "name": kind.name(),
                    "description": kind.description(),
                    "input_schema": kind.schema(),
                }),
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
    let mut end = max.saturating_sub(note.len()).min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{note}", &text[..end])
}

#[async_trait]
impl Tool for GithubTool {
    fn name(&self) -> &str {
        self.kind.name()
    }

    fn definition(&self) -> Value {
        self.definition.clone()
    }

    /// The transfer tools run scripts in the workspace, so they run in
    /// order with the other sandbox tools (commit, then push).
    fn uses_sandbox(&self) -> bool {
        matches!(self.kind, Kind::Push | Kind::Clone | Kind::Fetch)
    }

    fn category(&self) -> ToolCategory {
        ToolCategory::Github
    }

    async fn call(&self, ctx: &ToolContext<'_>, input: Value) -> Result<ToolOutput, ToolFatal> {
        let s = &self.service;
        let result = match self.kind {
            Kind::CreateRepo => match parse::<CreateArgs>(input) {
                Ok(a) => s.create_repo(ctx.agent, a).await,
                Err(f) => Err(f),
            },
            Kind::ListRepos => match parse::<NoArgs>(input) {
                Ok(_) => s.list_repos(ctx.agent).await,
                Err(f) => Err(f),
            },
            Kind::Push => match parse::<PushArgs>(input) {
                Ok(a) => s.push(ctx, a).await?,
                Err(f) => Err(f),
            },
            Kind::Clone => match parse::<CloneArgs>(input) {
                Ok(a) => s.clone_repo(ctx, a).await?,
                Err(f) => Err(f),
            },
            Kind::Fetch => match parse::<FetchArgs>(input) {
                Ok(a) => s.fetch_repo(ctx, a).await?,
                Err(f) => Err(f),
            },
            Kind::Pages => match parse::<PagesArgs>(input) {
                Ok(a) => s.pages(ctx.agent, a).await,
                Err(f) => Err(f),
            },
            Kind::PagesStatus => match parse::<RepoArgs>(input) {
                Ok(a) => s.pages_status(ctx.agent, a).await,
                Err(f) => Err(f),
            },
        };
        // Last line of defence: nothing token-shaped leaves the platform.
        Ok(match result {
            Ok(v) => ToolOutput::ok(truncate(
                scrub(
                    &serde_json::to_string_pretty(&v).expect("JSON values serialize"),
                    &[],
                ),
                ctx.max_result_bytes,
            )),
            Err(f) => ToolOutput::error(truncate(
                scrub(&f.render(ctx.agent), &[]),
                ctx.max_result_bytes,
            )),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_prefixed_and_schemas_closed() {
        for k in KINDS {
            assert!(k.name().starts_with("github_"));
            assert_eq!(
                k.schema()["additionalProperties"],
                json!(false),
                "{}",
                k.name()
            );
        }
    }

    #[test]
    fn truncation_respects_char_boundaries() {
        let t = truncate("é".repeat(100), 80);
        assert!(t.len() <= 80 && t.contains("[truncated"));
    }
}
