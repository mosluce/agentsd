//! Thin HTTP layer over GitHub's REST API and OAuth endpoint. Credentials
//! only ever travel in the `Authorization` header (never in URLs), so
//! transport errors, which name the URL, carry no secret.

use reqwest::Method;
use serde_json::Value;
use url::Url;

use crate::settings::GithubSettings;

/// REST API version pinned in every request.
pub const API_VERSION: &str = "2022-11-28";
/// Generic client name (GitHub requires a `User-Agent`).
pub const USER_AGENT: &str = "agents-hosting-github-connector";

/// A GitHub response: status and JSON body (`Null` when empty or not JSON).
#[derive(Debug, Clone)]
pub struct ApiResponse {
    pub status: u16,
    pub body: Value,
}

impl ApiResponse {
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// GitHub's `message` field, if any (safe to show: it never contains
    /// the request's credentials).
    pub fn message(&self) -> Option<&str> {
        self.body.get("message").and_then(Value::as_str)
    }
}

#[derive(Clone)]
pub struct Http {
    client: reqwest::Client,
}

impl Http {
    pub fn new(settings: &GithubSettings) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .timeout(settings.http_timeout)
            .user_agent(USER_AGENT)
            .build()
            .map_err(|e| format!("cannot build the HTTP client: {e}"))?;
        Ok(Self { client })
    }

    /// A REST call authenticated with `bearer` (App JWT, installation token
    /// or user token).
    pub async fn rest(
        &self,
        method: Method,
        url: Url,
        bearer: &str,
        body: Option<&Value>,
    ) -> Result<ApiResponse, String> {
        let mut req = self
            .client
            .request(method, url)
            .bearer_auth(bearer)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", API_VERSION);
        if let Some(body) = body {
            req = req.json(body);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("GitHub request failed: {}", e.without_url()))?;
        read(resp).await
    }

    /// A form POST to the OAuth token endpoint (JSON reply requested).
    pub async fn form(&self, url: Url, form: &[(&str, &str)]) -> Result<ApiResponse, String> {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(form)
            .finish();
        let resp = self
            .client
            .post(url)
            .header("Accept", "application/json")
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .map_err(|e| format!("GitHub request failed: {}", e.without_url()))?;
        read(resp).await
    }
}

async fn read(resp: reqwest::Response) -> Result<ApiResponse, String> {
    let status = resp.status().as_u16();
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("cannot read GitHub's reply: {}", e.without_url()))?;
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Ok(ApiResponse { status, body })
}
