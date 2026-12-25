//! agents-connector-github: agents keep the code they write in repos they
//! create in the workspace's own GitHub account or organization, and
//! publish static sites with GitHub Pages (github-connector).
//!
//! The platform authenticates as a GitHub App installed by a workspace
//! member, who also authorizes the App as themselves during installation:
//!
//! * the **user token** (refreshed from the stored, encrypted refresh
//!   token; [`UserTokens`]) creates repos and proves which installations
//!   the member can access;
//! * **installation tokens** ([`InstallationTokens`]), narrowed to one repo
//!   and the permissions of one purpose, do everything else.
//!
//! No GitHub credential is ever handed to an agent's sandbox, the model or
//! a tool result.

pub mod api;
pub mod git_host;
pub mod git_sandbox;
pub mod installation;
pub mod jwt;
pub mod scrub;
mod service;
pub mod settings;
mod tools;
pub mod user;
pub mod verify;
mod web;

pub use api::{ApiResponse, Http};
pub use git_host::{Fetched, GitError, HostGit, HostGitConfig, Pushed, Remote};
pub use git_sandbox::{WorkspaceBundle, bundle_branch, check_branch, clone_bundle, fetch_bundle};
pub use installation::{
    InstallationError, InstallationTokens, TokenPurpose, app_jwt, installation_exists,
};
pub use jwt::AppKey;
pub use scrub::{REDACTED, scrub};
pub use settings::{CONNECTOR_ID, GithubEndpoints, GithubSettings, SettingsError};
pub use user::{
    ConnectionStore, OAuthError, StoredConnections, TokenGrant, UserToken, UserTokenError,
    UserTokens, exchange_code, refresh,
};
pub use verify::{VerifiedInstallation, VerifyError, verify_installation};
pub use web::{CALLBACK_PATH, CHOOSE_PATH, CONNECT_PATH, PURPOSE_CONNECT};

use std::sync::Arc;

use agents_store::Store;

/// The GitHub integration: shared state behind the `github_*` tools (and,
/// later, the console connect flow).
#[derive(Clone)]
pub struct Github {
    service: Arc<service::Service>,
}

impl Github {
    /// `git` configures the host-side git runner (temporary directory,
    /// size and concurrency limits).
    pub fn new(
        settings: GithubSettings,
        store: Store,
        git: HostGitConfig,
    ) -> Result<Self, SettingsError> {
        let http = Http::new(&settings).map_err(SettingsError::Invalid)?;
        Ok(Self {
            service: Arc::new(service::Service::new(
                settings,
                store,
                http,
                HostGit::new(git),
            )),
        })
    }

    pub fn settings(&self) -> &GithubSettings {
        &self.service.settings
    }

    /// Public routes of the connect flow ([`CONNECT_PATH`],
    /// [`CALLBACK_PATH`]), to be merged into the platform's `PublicRouter`.
    pub fn router(&self) -> axum::Router {
        web::router(self.service.clone())
    }

    /// Record GitHub connections into `log`. Only the first call takes
    /// effect.
    pub fn set_security_log(&self, log: agents_store::SecurityLog) {
        let _ = self.service.security_log.set(log);
    }

    /// The signed link that starts the connect flow for `agent` on behalf
    /// of the member `user_id`, ending on the console page `return_to`
    /// (a relative `/console/...` path). `None` if `return_to` is not one.
    pub fn connect_url(
        &self,
        agent: &agents_core::AgentSpec,
        user_id: &str,
        return_to: &str,
    ) -> Option<url::Url> {
        if !agents_web::signed_link::valid_return_path(return_to) {
            return None;
        }
        let s = &self.service.settings;
        let payload = agents_web::LinkPayload::new(
            agent.tenant_id,
            agent.key,
            user_id,
            PURPOSE_CONNECT,
            std::time::SystemTime::now(),
            s.link_ttl,
        )
        .returning_to(return_to);
        let mut url = s.public(CONNECT_PATH);
        url.query_pairs_mut().append_pair(
            "t",
            &agents_web::signed_link::sign(&payload, s.link_signing_key.expose().as_bytes()),
        );
        Some(url)
    }

    /// Forgets `agent`'s GitHub authorization: deletes the stored
    /// credential and drops its cached token. The App installation and the
    /// agent's list of repos are kept. Returns whether a connection
    /// existed.
    pub async fn disconnect(
        &self,
        agent: &agents_store::AgentStore,
    ) -> Result<bool, agents_store::StoreError> {
        let had = agent.delete_github_connection().await?;
        self.service.user_tokens.invalidate(agent).await;
        Ok(had)
    }

    /// The `github_*` platform tools, in a stable order.
    pub fn tools(&self) -> Vec<Arc<dyn agents_core::tool::Tool>> {
        tools::tools(self.service.clone())
    }
}
