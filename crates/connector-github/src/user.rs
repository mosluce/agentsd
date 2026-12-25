//! User-to-server tokens (github-connector D1, D3).
//!
//! The authorizing member's access token (8 hours) is minted from the
//! agent's stored refresh token. GitHub rotates the refresh token on every
//! use and the previous one stops working at once, so for each agent:
//!
//! * refreshes are single-flight (one async lock per agent), and
//! * the new refresh token is stored before the new access token is used;
//!   when storing fails, or the agent was disconnected meanwhile, the new
//!   tokens are dropped.
//!
//! Access tokens only ever live in this process's memory.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agents_core::{AgentKey, TenantId};
use agents_store::{AgentStore, GithubConnection, GithubConnectionInfo, MasterKey, SecretString};
use async_trait::async_trait;
use serde_json::Value;

use crate::api::Http;
use crate::settings::GithubSettings;

/// Refresh this long before the access token's stated expiry.
pub const USER_TOKEN_MARGIN: Duration = Duration::from_secs(60);

/// Tokens from GitHub's OAuth endpoint (code exchange or refresh).
#[derive(Debug, Clone)]
pub struct TokenGrant {
    pub access_token: SecretString,
    pub refresh_token: SecretString,
    pub expires_in: Duration,
}

/// Why GitHub's OAuth endpoint gave no tokens.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OAuthError {
    /// `bad_refresh_token`: revoked by the user, expired, or already used.
    #[error("the GitHub authorization was revoked or has expired")]
    BadRefreshToken,
    /// `bad_verification_code`: the authorization code is invalid or used.
    #[error("the GitHub authorization code is invalid or has expired")]
    BadCode,
    #[error("{0}")]
    Other(String),
}

/// Exchanges codes and refreshes tokens at `login/oauth/access_token`.
pub async fn exchange_code(
    http: &Http,
    settings: &GithubSettings,
    code: &str,
) -> Result<TokenGrant, OAuthError> {
    token_request(http, settings, &[("code", code)]).await
}

pub async fn refresh(
    http: &Http,
    settings: &GithubSettings,
    refresh_token: &SecretString,
) -> Result<TokenGrant, OAuthError> {
    token_request(
        http,
        settings,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token.expose()),
        ],
    )
    .await
}

async fn token_request(
    http: &Http,
    settings: &GithubSettings,
    extra: &[(&str, &str)],
) -> Result<TokenGrant, OAuthError> {
    let mut form = vec![
        ("client_id", settings.client_id.as_str()),
        ("client_secret", settings.client_secret.expose()),
    ];
    form.extend_from_slice(extra);
    let resp = http
        .form(
            settings.endpoints.web_url("login/oauth/access_token"),
            &form,
        )
        .await
        .map_err(OAuthError::Other)?;
    // GitHub reports OAuth errors with HTTP 200 and an `error` field.
    if let Some(error) = resp.body.get("error").and_then(Value::as_str) {
        return Err(match error {
            "bad_refresh_token" => OAuthError::BadRefreshToken,
            "bad_verification_code" => OAuthError::BadCode,
            // Only the error code: descriptions are GitHub's prose.
            other => OAuthError::Other(format!("GitHub OAuth error {other}")),
        });
    }
    if !resp.is_success() {
        return Err(OAuthError::Other(format!(
            "GitHub's token endpoint answered HTTP {}",
            resp.status
        )));
    }
    let field = |name: &str| {
        resp.body
            .get(name)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|s| SecretString::new(s.to_owned()))
    };
    let (Some(access_token), Some(refresh_token)) = (field("access_token"), field("refresh_token"))
    else {
        return Err(OAuthError::Other(
            "GitHub returned no refresh token; the App must have expiring user tokens enabled"
                .into(),
        ));
    };
    let expires_in = resp
        .body
        .get("expires_in")
        .and_then(Value::as_u64)
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(8 * 3600));
    Ok(TokenGrant {
        access_token,
        refresh_token,
        expires_in,
    })
}

/// Where the agent's GitHub connection lives (the store in production; a
/// stand-in in tests that need storing to fail).
#[async_trait]
pub trait ConnectionStore: Send + Sync {
    /// The agent's connection, `Ok(None)` when not connected. Errors are
    /// short messages safe to show.
    async fn load(&self, agent: &AgentStore) -> Result<Option<GithubConnection>, String>;
    /// Replace the stored refresh token; `Ok(false)` when the agent has no
    /// connection any more.
    async fn save_refresh_token(
        &self,
        agent: &AgentStore,
        refresh_token: &SecretString,
    ) -> Result<bool, String>;
}

/// [`ConnectionStore`] over the agent's `github_connections` row.
pub struct StoredConnections<'a> {
    pub master_key: &'a MasterKey,
}

#[async_trait]
impl ConnectionStore for StoredConnections<'_> {
    async fn load(&self, agent: &AgentStore) -> Result<Option<GithubConnection>, String> {
        agent.github_connection(self.master_key).await.map_err(|e| {
            tracing::error!(agent = %agent.key(), error = %e, "cannot load GitHub connection");
            "cannot load the stored GitHub connection".to_owned()
        })
    }

    async fn save_refresh_token(
        &self,
        agent: &AgentStore,
        refresh_token: &SecretString,
    ) -> Result<bool, String> {
        agent
            .update_github_refresh_token(self.master_key, refresh_token)
            .await
            .map_err(|e| {
                tracing::error!(agent = %agent.key(), error = %e, "cannot store GitHub refresh token");
                "cannot store the renewed GitHub authorization".to_owned()
            })
    }
}

/// Why no user access token is available.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UserTokenError {
    #[error("GitHub is not connected for this agent")]
    NotConnected,
    /// The authorization was revoked or expired; connect again.
    #[error("the GitHub authorization for this agent was revoked or has expired")]
    Reauthorize,
    #[error("{0}")]
    Other(String),
}

/// A user access token and the connection it belongs to.
#[derive(Debug, Clone)]
pub struct UserToken {
    pub access_token: SecretString,
    pub info: GithubConnectionInfo,
}

struct Cached {
    token: SecretString,
    refresh_at: Instant,
}

type Slot = Arc<tokio::sync::Mutex<Option<Cached>>>;

/// Per-agent user access tokens, keyed by `(TenantId, AgentKey)`.
#[derive(Default)]
pub struct UserTokens {
    slots: Mutex<HashMap<(TenantId, AgentKey), Slot>>,
}

impl UserTokens {
    fn slot(&self, agent: &AgentStore) -> Slot {
        self.slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry((agent.tenant_id(), agent.key()))
            .or_default()
            .clone()
    }

    /// Cache a freshly issued access token (right after connecting).
    pub async fn put(&self, agent: &AgentStore, grant: &TokenGrant) {
        *self.slot(agent).lock().await = Some(Cached {
            token: grant.access_token.clone(),
            refresh_at: deadline(grant.expires_in),
        });
    }

    /// Forget the agent's access token (after a 401 or a disconnect); the
    /// next call refreshes.
    pub async fn invalidate(&self, agent: &AgentStore) {
        *self.slot(agent).lock().await = None;
    }

    /// A valid user access token for `agent`. The connection is read on
    /// every call, so a disconnect takes effect at once; the access token
    /// itself is reused until shortly before it expires.
    pub async fn access_token(
        &self,
        agent: &AgentStore,
        http: &Http,
        settings: &GithubSettings,
        store: &dyn ConnectionStore,
    ) -> Result<UserToken, UserTokenError> {
        let slot = self.slot(agent);
        let mut cached = slot.lock().await;
        let Some(conn) = store.load(agent).await.map_err(UserTokenError::Other)? else {
            *cached = None;
            return Err(UserTokenError::NotConnected);
        };
        if let Some(c) = cached.as_ref()
            && Instant::now() < c.refresh_at
        {
            return Ok(UserToken {
                access_token: c.token.clone(),
                info: conn.info,
            });
        }
        *cached = None;
        let grant = refresh(http, settings, &conn.refresh_token)
            .await
            .map_err(|e| match e {
                OAuthError::BadRefreshToken => {
                    tracing::warn!(agent = %agent.key(), "GitHub refresh token rejected");
                    UserTokenError::Reauthorize
                }
                OAuthError::BadCode => UserTokenError::Other(e.to_string()),
                OAuthError::Other(m) => UserTokenError::Other(m),
            })?;
        // The old refresh token is dead now: store the new one before use.
        match store.save_refresh_token(agent, &grant.refresh_token).await {
            Ok(true) => {}
            Ok(false) => return Err(UserTokenError::NotConnected),
            Err(m) => return Err(UserTokenError::Other(m)),
        }
        *cached = Some(Cached {
            token: grant.access_token.clone(),
            refresh_at: deadline(grant.expires_in),
        });
        Ok(UserToken {
            access_token: grant.access_token,
            info: conn.info,
        })
    }
}

fn deadline(expires_in: Duration) -> Instant {
    Instant::now() + expires_in.saturating_sub(USER_TOKEN_MARGIN)
}
