//! The console's "GitHub" tab over the GitHub connector (github-connector
//! D9): connecting enables the agent's connector, disconnecting deletes the
//! stored authorization and turns it off (the repo list and the App
//! installation stay). Every operation acts on the given agent only,
//! resolved through its own tenant.

use std::sync::Arc;

use agents_connector_github::{CONNECTOR_ID as GITHUB, Github};
use agents_core::AgentSpec;
use agents_store::{AgentStore, GithubOwnerType, RepoVisibility, Store, StoreError};
use agents_tenancy::AgentDirectory;
use agents_web::console::{
    GithubConsole, GithubConsoleError, GithubOwnerView, GithubRepoView, GithubState,
};
use async_trait::async_trait;

/// [`GithubConsole`] of the platform (`[github]` configured).
pub struct ConsoleGithub {
    github: Github,
    store: Store,
    directory: Arc<AgentDirectory>,
}

impl ConsoleGithub {
    pub fn new(github: Github, store: Store, directory: Arc<AgentDirectory>) -> Self {
        Self {
            github,
            store,
            directory,
        }
    }

    async fn agent(&self, spec: &AgentSpec) -> Result<AgentStore, GithubConsoleError> {
        self.store
            .tenant(spec.tenant_id)
            .agent(spec.key)
            .await
            .map_err(|e| failed(spec, e))
    }
}

fn failed(spec: &AgentSpec, e: impl std::fmt::Display) -> GithubConsoleError {
    tracing::error!(tenant = %spec.tenant_id, agent = %spec.id, error = %e, "GitHub console operation failed");
    GithubConsoleError::Failed("internal error".into())
}

#[async_trait]
impl GithubConsole for ConsoleGithub {
    async fn state(&self, agent: &AgentSpec) -> Result<GithubState, GithubConsoleError> {
        let store = self.agent(agent).await?;
        let owner = store
            .github_connection_info()
            .await
            .map_err(|e| failed(agent, e))?
            .map(|c| GithubOwnerView {
                login: c.owner_login,
                organization: c.owner_type == GithubOwnerType::Organization,
            });
        let repos = store
            .agent_github_repos()
            .await
            .map_err(|e| failed(agent, e))?
            .into_iter()
            .map(|r| GithubRepoView {
                repo_id: r.repo_id,
                full_name: r.full_name,
                private: r.visibility == RepoVisibility::Private,
                pages_url: r.pages_url,
                created_at: r.created_at,
            })
            .collect();
        Ok(GithubState {
            enabled: agent.has_connector(GITHUB),
            owner,
            repos,
        })
    }

    async fn connect(
        &self,
        agent: &AgentSpec,
        user_id: &str,
        return_to: &str,
    ) -> Result<String, GithubConsoleError> {
        let spec = match self
            .directory
            .enable_connector(agent.tenant_id, agent.key, GITHUB)
            .await
        {
            Ok(Some((spec, added))) => {
                if added {
                    tracing::info!(tenant = %agent.tenant_id, agent = %agent.id, "GitHub enabled from the console");
                }
                spec
            }
            Ok(None) => return Err(failed(agent, "the agent no longer exists")),
            Err(e) => return Err(failed(agent, e)),
        };
        self.github
            .connect_url(&spec, user_id, return_to)
            .map(|u| u.to_string())
            .ok_or_else(|| failed(agent, format!("invalid return path {return_to:?}")))
    }

    async fn disconnect(&self, agent: &AgentSpec) -> Result<bool, GithubConsoleError> {
        let had = match self.agent(agent).await {
            Ok(store) => self
                .github
                .disconnect(&store)
                .await
                .map_err(|e| failed(agent, e))?,
            Err(e) => return Err(e),
        };
        match self
            .directory
            .disable_connector(agent.tenant_id, agent.key, GITHUB)
            .await
        {
            Ok(Some((_, removed))) => {
                if removed {
                    tracing::info!(tenant = %agent.tenant_id, agent = %agent.id, "GitHub disabled from the console");
                }
            }
            Ok(None) => {}
            Err(e) => return Err(failed(agent, e)),
        }
        Ok(had)
    }

    async fn remove_repo(
        &self,
        agent: &AgentSpec,
        repo_id: i64,
    ) -> Result<bool, GithubConsoleError> {
        let store = self.agent(agent).await?;
        match store.remove_agent_github_repo(repo_id).await {
            Ok(removed) => {
                if removed {
                    tracing::info!(tenant = %agent.tenant_id, agent = %agent.id, repo_id, "GitHub repo removed from the agent's list");
                }
                Ok(removed)
            }
            Err(StoreError::NotFound(_)) => Ok(false),
            Err(e) => Err(failed(agent, e)),
        }
    }
}
