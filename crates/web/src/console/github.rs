//! The agent page's "GitHub" tab (github-connector D9): connection status,
//! where new repos are created and the agent's own repos.
//!
//! The console reaches the connector only through [`GithubConsole`],
//! implemented by the daemon; `agents-web` does not depend on the connector
//! crate. Connect is a POST answering with a 303 to the connector's signed
//! link, which leads through GitHub and back to this tab with
//! `?google=github-<outcome>`. Disconnect and removing a repo run here and
//! come back with a flash message.

use std::sync::Arc;

use agents_core::AgentSpec;
use agents_store::{EventDetail, SecurityEventKind};
use askama::Template;
use async_trait::async_trait;
use axum::extract::{Path, RawQuery};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use chrono::{DateTime, Utc};

use super::Message;
use super::agents::{AgentHead, AgentTab, agent_head, find, record};
use super::google::ResultAlert;
use super::view::{self, Flash, FormErrors, Shell, render};
use super::workspace::Ws;
use crate::signed_link::{RESULT_PARAM, results};

// ----- the connector -------------------------------------------------------------

/// Where an agent's new repos are created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubOwnerView {
    pub login: String,
    /// An organization (otherwise a personal account).
    pub organization: bool,
}

/// One repo of the agent's list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubRepoView {
    pub repo_id: i64,
    /// Last known `owner/name`.
    pub full_name: String,
    pub private: bool,
    pub pages_url: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// An agent's GitHub state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GithubState {
    /// The `github` connector is enabled for the agent.
    pub enabled: bool,
    /// The stored connection, if any.
    pub owner: Option<GithubOwnerView>,
    /// The agent's repos, oldest first (kept after disconnecting).
    pub repos: Vec<GithubRepoView>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GithubConsoleError {
    /// Anything else (storage); logged by the implementation.
    #[error("{0}")]
    Failed(String),
}

/// GitHub operations for one agent, as the console needs them. Connect
/// enables the agent's connector first; disconnect turns it off.
/// Implementations must act only on `agent` (resolved through its own
/// tenant).
#[async_trait]
pub trait GithubConsole: Send + Sync {
    async fn state(&self, agent: &AgentSpec) -> Result<GithubState, GithubConsoleError>;
    /// Enables GitHub for `agent` and returns the signed link that starts
    /// the connect flow, coming back to `return_to`.
    async fn connect(
        &self,
        agent: &AgentSpec,
        user_id: &str,
        return_to: &str,
    ) -> Result<String, GithubConsoleError>;
    /// Deletes the stored authorization and turns GitHub off for `agent`;
    /// keeps its repo list and the App installation. Returns whether a
    /// connection existed.
    async fn disconnect(&self, agent: &AgentSpec) -> Result<bool, GithubConsoleError>;
    /// Removes `repo_id` from the agent's list only (the repo stays at
    /// GitHub). Returns whether it was listed.
    async fn remove_repo(
        &self,
        agent: &AgentSpec,
        repo_id: i64,
    ) -> Result<bool, GithubConsoleError>;
}

// ----- the tab -------------------------------------------------------------------

pub struct RepoRow {
    pub repo_id: i64,
    pub full_name: String,
    pub visibility: String,
    pub created: String,
    pub url: String,
    pub pages_url: Option<String>,
}

#[derive(Template)]
#[template(path = "console/agent_github.html")]
pub struct AgentGithubPage {
    pub shell: Shell,
    pub ws_url: String,
    pub head: AgentHead,
    pub errors: FormErrors,
    /// `/console/w/{ws}/agents/{agent}/github`.
    pub action: String,
    pub result: Option<ResultAlert>,
    pub connected: bool,
    /// "Repos are created in …".
    pub owner_line: Option<String>,
    pub repos: Vec<RepoRow>,
}

fn tab_path(slug: &str) -> String {
    format!("/agents/{slug}/github")
}

/// The connector when the "GitHub" tab is shown (`[github]` configured).
pub(crate) fn github_tab(ws: &Ws) -> Option<Arc<dyn GithubConsole>> {
    ws.app.deps.github.clone()
}

async fn target(ws: &Ws, slug: &str) -> Result<(Arc<dyn GithubConsole>, AgentSpec), Box<Response>> {
    let Some(github) = github_tab(ws) else {
        return Err(Box::new(ws.not_found().await));
    };
    let Some(spec) = find(ws, slug) else {
        return Err(Box::new(ws.not_found().await));
    };
    Ok((github, spec))
}

/// The alert for a known `?google=github-…` outcome.
fn result_alert(ws: &Ws, raw: Option<&str>) -> Option<ResultAlert> {
    let value = raw.and_then(|q| {
        url::form_urlencoded::parse(q.as_bytes())
            .find(|(k, _)| k == RESULT_PARAM)
            .map(|(_, v)| v.into_owned())
    })?;
    let tr = ws.tr();
    let (tone, key) = match value.as_str() {
        results::GITHUB_CONNECTED => ("success", "agents-github-result-connected"),
        results::GITHUB_CANCELLED => ("info", "agents-github-result-cancelled"),
        results::GITHUB_PENDING_APPROVAL => ("info", "agents-github-result-pending-approval"),
        results::GITHUB_REFUSED => ("danger", "agents-github-result-refused"),
        results::GITHUB_ERROR => ("danger", "agents-github-result-error"),
        _ => return None,
    };
    Some(ResultAlert {
        tone,
        icon: view::tone_icon(tone),
        text: tr.t(key),
    })
}

/// `GET /console/w/{ws}/agents/{agent}/github`.
pub(crate) async fn page(
    ws: Ws,
    Path((_, slug)): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> Response {
    let (github, spec) = match target(&ws, &slug).await {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    let r = match record(&ws, &slug).await {
        Ok(Some(r)) => r,
        Ok(None) => return ws.not_found().await,
        Err(e) => return ws.internal_error(&e).await,
    };
    let state = match github.state(&spec).await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    let tr = ws.tr();
    let owner_line = state.owner.as_ref().map(|o| {
        tr.t1(
            if o.organization {
                "agents-github-owner-org"
            } else {
                "agents-github-owner-user"
            },
            "owner",
            &o.login,
        )
    });
    let repos = state
        .repos
        .into_iter()
        .map(|repo| RepoRow {
            url: format!("https://github.com/{}", repo.full_name),
            visibility: tr.t(if repo.private {
                "agents-github-visibility-private"
            } else {
                "agents-github-visibility-public"
            }),
            created: view::date(repo.created_at),
            repo_id: repo.repo_id,
            full_name: repo.full_name,
            pages_url: repo.pages_url,
        })
        .collect();
    let head = match agent_head(&ws, &r, AgentTab::Github, None).await {
        Ok(h) => h,
        Err(resp) => return *resp,
    };
    let st = match ws.status().await {
        Ok(s) => s,
        Err(e) => return ws.internal_error(&e).await,
    };
    render(
        StatusCode::OK,
        &AgentGithubPage {
            shell: ws.shell("agents", &st).await,
            ws_url: ws.url(""),
            head,
            errors: FormErrors::default(),
            action: ws.url(&tab_path(&slug)),
            result: result_alert(&ws, query.as_deref()),
            connected: state.owner.is_some() && state.enabled,
            owner_line,
            repos,
        },
    )
}

async fn failed(ws: &Ws, slug: &str) -> Response {
    ws.redirect_with(
        &tab_path(slug),
        Flash::warning(Message::new("agents-github-flash-failed")),
    )
    .await
}

/// `POST .../github/connect`: enable GitHub and go to GitHub.
pub(crate) async fn connect(ws: Ws, Path((_, slug)): Path<(String, String)>) -> Response {
    let (github, spec) = match target(&ws, &slug).await {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    let back_to = ws.url(&tab_path(&slug));
    match github.connect(&spec, &ws.session.user_id, &back_to).await {
        Ok(url) => Redirect::to(&url).into_response(),
        Err(_) => failed(&ws, &slug).await,
    }
}

/// `POST .../github/disconnect`: recorded as `github_disconnected` when a
/// connection existed.
pub(crate) async fn disconnect(ws: Ws, Path((_, slug)): Path<(String, String)>) -> Response {
    let (github, spec) = match target(&ws, &slug).await {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    match github.disconnect(&spec).await {
        Ok(had) => {
            if had {
                ws.record(
                    ws.event(SecurityEventKind::GithubDisconnected)
                        .detail(EventDetail {
                            agent: Some(spec.id.to_string()),
                            ..EventDetail::default()
                        }),
                );
            }
            ws.redirect_with(
                &tab_path(&slug),
                Flash::success(Message::new("agents-github-flash-disconnected")),
            )
            .await
        }
        Err(_) => failed(&ws, &slug).await,
    }
}

/// `POST .../github/repos/{repo_id}/remove`: forget one repo (it stays at
/// GitHub).
pub(crate) async fn remove_repo(
    ws: Ws,
    Path((_, slug, repo_id)): Path<(String, String, String)>,
) -> Response {
    let (github, spec) = match target(&ws, &slug).await {
        Ok(t) => t,
        Err(resp) => return *resp,
    };
    let Ok(repo_id) = repo_id.parse::<i64>() else {
        return ws.not_found().await;
    };
    match github.remove_repo(&spec, repo_id).await {
        Ok(true) => {
            ws.redirect_with(
                &tab_path(&slug),
                Flash::success(Message::new("agents-github-flash-removed")),
            )
            .await
        }
        Ok(false) => ws.not_found().await,
        Err(_) => failed(&ws, &slug).await,
    }
}
