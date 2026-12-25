//! Installation ownership check (github-connector D2).
//!
//! The `installation_id` in the setup callback is a query parameter anyone
//! can change. Before an installation is saved for an agent, the platform
//! asks GitHub — with the user token from this same authorization — which
//! installations the user can access, and requires the id to be one of them
//! and to belong to the platform's own App.

use agents_store::{GithubOwnerType, SecretString};
use reqwest::Method;
use serde_json::Value;

use crate::api::Http;
use crate::settings::GithubSettings;

/// Most pages of `GET /user/installations` read (100 per page).
pub const MAX_INSTALLATION_PAGES: u32 = 10;

/// A verified installation: where the agent's repos will be created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedInstallation {
    pub installation_id: i64,
    pub owner_login: String,
    pub owner_id: i64,
    pub owner_type: GithubOwnerType,
    /// The authorizing GitHub user.
    pub github_user_id: i64,
    pub github_login: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VerifyError {
    /// The user cannot access this installation (or it does not exist).
    #[error("the GitHub installation is not accessible to the authorizing user")]
    NotAccessible,
    /// The installation belongs to another GitHub App.
    #[error("the GitHub installation belongs to another app")]
    WrongApp,
    /// The installation is on an account type the connector does not
    /// support (e.g. an enterprise).
    #[error("unsupported GitHub account type")]
    UnsupportedAccount,
    #[error("{0}")]
    Other(String),
}

impl VerifyError {
    /// Short reason for the security log (no identifiers, no secrets).
    pub fn reason(&self) -> &'static str {
        match self {
            Self::NotAccessible => "installation not accessible to user",
            Self::WrongApp => "installation of another app",
            Self::UnsupportedAccount => "unsupported account type",
            Self::Other(_) => "verification failed",
        }
    }
}

/// Verifies that `installation_id` is an installation of the platform's App
/// that the owner of `user_token` can access.
pub async fn verify_installation(
    http: &Http,
    settings: &GithubSettings,
    user_token: &SecretString,
    installation_id: i64,
) -> Result<VerifiedInstallation, VerifyError> {
    let user = get(http, settings, user_token, "user").await?;
    let github_user_id = user
        .get("id")
        .and_then(Value::as_i64)
        .ok_or_else(|| VerifyError::Other("GitHub returned no user id".into()))?;
    let github_login = user
        .get("login")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    for page in 1..=MAX_INSTALLATION_PAGES {
        let body = get(
            http,
            settings,
            user_token,
            &format!("user/installations?per_page=100&page={page}"),
        )
        .await?;
        let list = body
            .get("installations")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if let Some(inst) = list
            .iter()
            .find(|i| i.get("id").and_then(Value::as_i64) == Some(installation_id))
        {
            if inst.get("app_id").and_then(Value::as_u64) != Some(settings.app_id) {
                return Err(VerifyError::WrongApp);
            }
            let account = inst.get("account").unwrap_or(&Value::Null);
            let owner_type = account
                .get("type")
                .and_then(Value::as_str)
                .and_then(GithubOwnerType::parse)
                .ok_or(VerifyError::UnsupportedAccount)?;
            let owner_login = account
                .get("login")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or(VerifyError::UnsupportedAccount)?
                .to_owned();
            let owner_id = account
                .get("id")
                .and_then(Value::as_i64)
                .ok_or(VerifyError::UnsupportedAccount)?;
            return Ok(VerifiedInstallation {
                installation_id,
                owner_login,
                owner_id,
                owner_type,
                github_user_id,
                github_login,
            });
        }
        if list.len() < 100 {
            break;
        }
    }
    Err(VerifyError::NotAccessible)
}

/// The installations of the platform's App that the owner of
/// `user_token` can access, on supported account types, in GitHub's order
/// (the connect flow's chooser, github-connector D1).
pub async fn app_installations(
    http: &Http,
    settings: &GithubSettings,
    user_token: &SecretString,
) -> Result<Vec<VerifiedInstallation>, VerifyError> {
    let user = get(http, settings, user_token, "user").await?;
    let github_user_id = user
        .get("id")
        .and_then(Value::as_i64)
        .ok_or_else(|| VerifyError::Other("GitHub returned no user id".into()))?;
    let github_login = user
        .get("login")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let mut out = Vec::new();
    for page in 1..=MAX_INSTALLATION_PAGES {
        let body = get(
            http,
            settings,
            user_token,
            &format!("user/installations?per_page=100&page={page}"),
        )
        .await?;
        let list = body
            .get("installations")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for inst in &list {
            if inst.get("app_id").and_then(Value::as_u64) != Some(settings.app_id) {
                continue;
            }
            let Some(installation_id) = inst.get("id").and_then(Value::as_i64) else {
                continue;
            };
            let account = inst.get("account").unwrap_or(&Value::Null);
            let (Some(owner_type), Some(owner_login), Some(owner_id)) = (
                account
                    .get("type")
                    .and_then(Value::as_str)
                    .and_then(GithubOwnerType::parse),
                account
                    .get("login")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty()),
                account.get("id").and_then(Value::as_i64),
            ) else {
                continue;
            };
            out.push(VerifiedInstallation {
                installation_id,
                owner_login: owner_login.to_owned(),
                owner_id,
                owner_type,
                github_user_id,
                github_login: github_login.clone(),
            });
        }
        if list.len() < 100 {
            break;
        }
    }
    Ok(out)
}

async fn get(
    http: &Http,
    settings: &GithubSettings,
    token: &SecretString,
    path: &str,
) -> Result<Value, VerifyError> {
    let resp = http
        .rest(
            Method::GET,
            settings.endpoints.api_url(path),
            token.expose(),
            None,
        )
        .await
        .map_err(VerifyError::Other)?;
    if !resp.is_success() {
        return Err(VerifyError::Other(format!(
            "GitHub answered HTTP {} while verifying the installation",
            resp.status
        )));
    }
    Ok(resp.body)
}
