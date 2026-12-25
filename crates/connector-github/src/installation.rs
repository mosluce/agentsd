//! Installation access tokens (github-connector D3): minted with the App
//! JWT, always narrowed to one repository and to the permissions of one
//! purpose, and cached in memory until 5 minutes before they expire.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use agents_store::SecretString;
use reqwest::Method;
use serde_json::{Value, json};

use crate::api::Http;
use crate::settings::GithubSettings;

/// Drop a cached installation token this long before GitHub's expiry.
pub const INSTALLATION_TOKEN_MARGIN: Duration = Duration::from_secs(5 * 60);

/// What an installation token is for; decides its permissions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TokenPurpose {
    /// Look up a repo (`GET /repositories/{id}`).
    Metadata,
    /// clone / fetch.
    ContentsRead,
    /// push.
    ContentsWrite,
    /// Read the Pages site and its latest build.
    PagesStatus,
    /// Create or update the Pages site. GitHub requires `administration`
    /// write besides `pages` write for both (spike, 2026-12-23).
    PagesWrite,
}

impl TokenPurpose {
    /// The `permissions` object requested for the token.
    pub fn permissions(self) -> Value {
        match self {
            Self::Metadata => json!({"metadata": "read"}),
            Self::ContentsRead => json!({"contents": "read"}),
            Self::ContentsWrite => json!({"contents": "write"}),
            // Only `pages: write` was verified to read the site.
            Self::PagesStatus => json!({"pages": "write"}),
            Self::PagesWrite => json!({"pages": "write", "administration": "write"}),
        }
    }
}

/// Why no installation token could be minted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InstallationError {
    /// The installation no longer exists (the App was uninstalled): the
    /// agent must be connected again.
    #[error("the GitHub App is no longer installed on this account")]
    Gone,
    /// The repository was deleted or is outside the installation's
    /// repository selection; GitHub does not tell which (spike: 422).
    #[error("the repository was deleted or is not in the GitHub App's repository access")]
    RepoInaccessible,
    #[error("{0}")]
    Other(String),
}

struct Cached {
    token: SecretString,
    refresh_at: Instant,
}

type CacheKey = (i64, Option<i64>, TokenPurpose);

/// Mints and caches installation tokens.
#[derive(Default)]
pub struct InstallationTokens {
    cache: Mutex<HashMap<CacheKey, Cached>>,
}

impl InstallationTokens {
    /// A token of `installation_id` for `purpose`, limited to `repo_id`
    /// (`None` only for installation-wide lookups).
    pub async fn token(
        &self,
        http: &Http,
        settings: &GithubSettings,
        installation_id: i64,
        repo_id: Option<i64>,
        purpose: TokenPurpose,
    ) -> Result<SecretString, InstallationError> {
        let key = (installation_id, repo_id, purpose);
        if let Some(c) = self.lock().get(&key)
            && Instant::now() < c.refresh_at
        {
            return Ok(c.token.clone());
        }
        let jwt = app_jwt(settings).map_err(InstallationError::Other)?;
        let mut body = json!({"permissions": purpose.permissions()});
        if let Some(id) = repo_id {
            body["repository_ids"] = json!([id]);
        }
        let url = settings.endpoints.api_url(&format!(
            "app/installations/{installation_id}/access_tokens"
        ));
        let resp = http
            .rest(Method::POST, url, jwt.expose(), Some(&body))
            .await
            .map_err(InstallationError::Other)?;
        match resp.status {
            201 | 200 => {}
            404 => return Err(InstallationError::Gone),
            422 => return Err(InstallationError::RepoInaccessible),
            s => {
                return Err(InstallationError::Other(format!(
                    "GitHub refused an installation token (HTTP {s}{})",
                    resp.message().map(|m| format!(": {m}")).unwrap_or_default()
                )));
            }
        }
        let token = resp
            .body
            .get("token")
            .and_then(Value::as_str)
            .ok_or_else(|| InstallationError::Other("GitHub returned no token".into()))?;
        let token = SecretString::new(token.to_owned());
        let lifetime = resp
            .body
            .get("expires_at")
            .and_then(Value::as_str)
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .and_then(|at| (at.to_utc() - chrono::Utc::now()).to_std().ok())
            .unwrap_or_default();
        if lifetime > INSTALLATION_TOKEN_MARGIN {
            self.lock().insert(
                key,
                Cached {
                    token: token.clone(),
                    refresh_at: Instant::now() + (lifetime - INSTALLATION_TOKEN_MARGIN),
                },
            );
        }
        Ok(token)
    }

    /// Forget every cached token of `installation_id` (after it was found
    /// uninstalled, or a token was rejected).
    pub fn forget_installation(&self, installation_id: i64) {
        self.lock().retain(|(id, _, _), _| *id != installation_id);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<CacheKey, Cached>> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Whether the installation still exists (`GET /app/installations/{id}`
/// with the App JWT): `false` on 404, which means the App was uninstalled.
pub async fn installation_exists(
    http: &Http,
    settings: &GithubSettings,
    installation_id: i64,
) -> Result<bool, String> {
    let jwt = app_jwt(settings)?;
    let url = settings
        .endpoints
        .api_url(&format!("app/installations/{installation_id}"));
    let resp = http.rest(Method::GET, url, jwt.expose(), None).await?;
    match resp.status {
        200 => Ok(true),
        404 => Ok(false),
        s => Err(format!(
            "cannot look up the GitHub App installation (HTTP {s})"
        )),
    }
}

/// The App JWT, issued now.
pub fn app_jwt(settings: &GithubSettings) -> Result<SecretString, String> {
    settings
        .app_key
        .app_jwt(&settings.client_id, chrono::Utc::now().timestamp())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_write_includes_administration() {
        assert_eq!(
            TokenPurpose::PagesWrite.permissions(),
            json!({"pages": "write", "administration": "write"})
        );
        for p in [
            TokenPurpose::Metadata,
            TokenPurpose::ContentsRead,
            TokenPurpose::ContentsWrite,
            TokenPurpose::PagesStatus,
        ] {
            assert!(p.permissions().get("administration").is_none(), "{p:?}");
        }
    }
}
