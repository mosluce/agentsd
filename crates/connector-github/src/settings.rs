//! Settings derived from the platform configuration (github-connector D8),
//! plus GitHub's endpoints (configurable so tests can point them at a local
//! mock).

use std::fmt;
use std::time::Duration;

use agents_core::config::{Config, GithubSecrets, Secrets};
use agents_store::{MasterKey, SecretString};
use url::Url;

use crate::jwt::AppKey;

/// Connector id, as used in agent configuration.
pub const CONNECTOR_ID: &str = "github";

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("invalid GitHub settings: {0}")]
    Invalid(String),
}

/// Base URLs of GitHub's REST API, of github.com (OAuth token exchange,
/// App installation page) and of git over HTTPS. All end with `/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubEndpoints {
    pub api: Url,
    pub web: Url,
    /// Base of repository URLs (`<git><owner>/<name>.git`), also the scope
    /// the git auth header applies to.
    pub git: Url,
}

impl Default for GithubEndpoints {
    fn default() -> Self {
        Self {
            api: Url::parse("https://api.github.com/").expect("static URL"),
            web: Url::parse("https://github.com/").expect("static URL"),
            git: Url::parse("https://github.com/").expect("static URL"),
        }
    }
}

impl GithubEndpoints {
    /// Endpoints under one base (tests): `<base>api/`, `<base>web/` and
    /// `<base>git/`.
    pub fn under(base: &Url) -> Self {
        let base = ensure_slash(base);
        Self {
            api: base.join("api/").expect("relative path"),
            web: base.join("web/").expect("relative path"),
            git: base.join("git/").expect("relative path"),
        }
    }

    /// The credential-free URL of a repository, e.g.
    /// `https://github.com/acme/site.git`.
    pub fn repo_git_url(&self, full_name: &str) -> String {
        format!("{}{full_name}.git", ensure_slash(&self.git))
    }

    /// `path` (without leading `/`) under the REST API base.
    pub fn api_url(&self, path: &str) -> Url {
        self.api
            .join(path.trim_start_matches('/'))
            .expect("API paths are relative")
    }

    /// `path` (without leading `/`) under github.com.
    pub fn web_url(&self, path: &str) -> Url {
        self.web
            .join(path.trim_start_matches('/'))
            .expect("web paths are relative")
    }
}

fn ensure_slash(url: &Url) -> Url {
    let mut url = url.clone();
    if !url.path().ends_with('/') {
        let path = format!("{}/", url.path());
        url.set_path(&path);
    }
    url
}

/// Everything the connector needs. `Debug` never prints secrets.
#[derive(Clone)]
pub struct GithubSettings {
    /// Public HTTPS base URL of the platform (OAuth callback, console links).
    pub public_url: Url,
    pub app_id: u64,
    /// App client id: JWT issuer and OAuth client.
    pub client_id: String,
    /// App slug (`https://github.com/apps/<slug>`).
    pub slug: String,
    pub client_secret: SecretString,
    pub app_key: AppKey,
    /// Encrypts stored refresh tokens.
    pub master_key: MasterKey,
    pub endpoints: GithubEndpoints,
    /// Timeout of each request to GitHub's API.
    pub http_timeout: Duration,
    /// Verifies the console's signed connect links.
    pub link_signing_key: SecretString,
    /// How long a connect flow may take (link and state).
    pub link_ttl: Duration,
}

impl fmt::Debug for GithubSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GithubSettings")
            .field("public_url", &self.public_url.as_str())
            .field("app_id", &self.app_id)
            .field("client_id", &self.client_id)
            .field("slug", &self.slug)
            .field("client_secret", &"<redacted>")
            .field("app_key", &self.app_key)
            .field("master_key", &"<redacted>")
            .field("endpoints", &self.endpoints)
            .field("http_timeout", &self.http_timeout)
            .field("link_signing_key", &"<redacted>")
            .field("link_ttl", &self.link_ttl)
            .finish()
    }
}

impl GithubSettings {
    pub const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(60);
    pub const DEFAULT_LINK_TTL: Duration = Duration::from_secs(15 * 60);

    /// `path` under the platform's public URL.
    pub fn public(&self, path: &str) -> Url {
        ensure_slash(&self.public_url)
            .join(path.trim_start_matches('/'))
            .expect("route paths are valid relative URLs")
    }

    /// The GitHub App's installation page, carrying `state`.
    pub fn install_url(&self, state: &str) -> Url {
        let mut url = self
            .endpoints
            .web_url(&format!("apps/{}/installations/new", self.slug));
        url.query_pairs_mut().append_pair("state", state);
        url
    }

    /// GitHub's OAuth authorization page for this App, carrying `state`
    /// and coming back to the platform's callback. Used when the
    /// installation step came back without a code (the App was already
    /// installed, so GitHub showed its settings page instead).
    pub fn authorize_url(&self, state: &str) -> Url {
        let mut url = self.endpoints.web_url("login/oauth/authorize");
        url.query_pairs_mut()
            .append_pair("client_id", &self.client_id)
            .append_pair(
                "redirect_uri",
                self.public(crate::web::CALLBACK_PATH).as_str(),
            )
            .append_pair("state", state);
        url
    }

    pub(crate) fn link_key(&self) -> &[u8] {
        self.link_signing_key.expose().as_bytes()
    }

    /// Build settings from the platform config. `Ok(None)` without a
    /// `[github]` section. An unusable private key fails here, so the
    /// platform refuses to start (github-connector spec).
    pub fn from_config(
        config: &Config,
        secrets: &Secrets,
        github: Option<&GithubSecrets>,
    ) -> Result<Option<Self>, SettingsError> {
        let Some(gh) = &config.github else {
            return Ok(None);
        };
        let github = github.ok_or_else(|| {
            SettingsError::Invalid(format!(
                "{} and {} are required with [github]",
                GithubSecrets::APP_PRIVATE_KEY,
                GithubSecrets::CLIENT_SECRET
            ))
        })?;
        let app_key = AppKey::from_pem(&github.app_private_key_pem)
            .map_err(|e| SettingsError::Invalid(format!("GitHub App private key: {e}")))?;
        let master_key = MasterKey::from_base64(&secrets.master_key)
            .map_err(|e| SettingsError::Invalid(format!("{}: {e}", Secrets::MASTER_KEY)))?;
        Ok(Some(Self {
            public_url: config.public_url.clone(),
            app_id: gh.app_id,
            client_id: gh.client_id.clone(),
            slug: gh.slug.clone(),
            client_secret: SecretString::new(github.client_secret.clone()),
            app_key,
            master_key,
            endpoints: GithubEndpoints::default(),
            http_timeout: Self::DEFAULT_HTTP_TIMEOUT,
            link_signing_key: SecretString::new(secrets.link_signing_key.clone()),
            link_ttl: Self::DEFAULT_LINK_TTL,
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;

    use super::*;

    const PEM: &str = include_str!("../tests/fixtures/test-app-key.pem");

    fn config(with_github: bool) -> Config {
        let github = if with_github {
            "[github]\napp_id = 6357693\nclient_id = \"Iv23liCLIENT\"\nslug = \"agents-test\"\n"
        } else {
            ""
        };
        Config::parse(&format!(
            r#"
data_dir = "/var/lib/agents"
public_url = "https://agents.example.com"

[runtime_image]
image = "agents-tools:1"

[model_provider]
kind = "anthropic"
model = "claude-test"

[model_provider.price]
input_per_mtok_micros = 1
output_per_mtok_micros = 1
cache_write_per_mtok_micros = 1
cache_read_per_mtok_micros = 1

{github}"#
        ))
        .unwrap()
    }

    fn secrets(cfg: &Config) -> Secrets {
        let vars: HashMap<String, String> = [
            ("AGENTS_MASTER_KEY".to_owned(), STANDARD.encode([7u8; 32])),
            ("AGENTS_LINK_SIGNING_KEY".to_owned(), "link".to_owned()),
        ]
        .into();
        Secrets::from_map(cfg, &vars).unwrap()
    }

    fn gh(pem: &str) -> GithubSecrets {
        GithubSecrets {
            app_private_key_pem: pem.to_owned(),
            client_secret: "SECRET-CS".to_owned(),
        }
    }

    #[test]
    fn absent_without_section() {
        let cfg = config(false);
        assert!(
            GithubSettings::from_config(&cfg, &secrets(&cfg), None)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn built_from_section_and_secrets() {
        let cfg = config(true);
        let s = GithubSettings::from_config(&cfg, &secrets(&cfg), Some(&gh(PEM)))
            .unwrap()
            .unwrap();
        assert_eq!(s.app_id, 6357693);
        assert_eq!(s.client_id, "Iv23liCLIENT");
        assert_eq!(s.slug, "agents-test");
        assert_eq!(s.endpoints, GithubEndpoints::default());
        let dbg = format!("{s:?}");
        assert!(!dbg.contains("SECRET") && !dbg.contains("PRIVATE"), "{dbg}");
    }

    #[test]
    fn unusable_key_or_missing_secrets_fail() {
        let cfg = config(true);
        let err = GithubSettings::from_config(&cfg, &secrets(&cfg), None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("GITHUB_APP_PRIVATE_KEY"), "{err}");
        let bad = "-----BEGIN RSA PRIVATE KEY-----\nU0VDUkVU\n-----END RSA PRIVATE KEY-----\n";
        let err = GithubSettings::from_config(&cfg, &secrets(&cfg), Some(&gh(bad)))
            .unwrap_err()
            .to_string();
        assert!(err.contains("private key"), "{err}");
        assert!(!err.contains("U0VD") && !err.contains("SECRET"), "{err}");
    }

    #[test]
    fn endpoints_join_paths() {
        let e = GithubEndpoints::under(&Url::parse("http://127.0.0.1:9/mock").unwrap());
        assert_eq!(
            e.api_url("/app/installations/1").as_str(),
            "http://127.0.0.1:9/mock/api/app/installations/1"
        );
        assert_eq!(
            e.web_url("login/oauth/access_token").as_str(),
            "http://127.0.0.1:9/mock/web/login/oauth/access_token"
        );
        let d = GithubEndpoints::default();
        assert_eq!(
            d.api_url("user/repos").as_str(),
            "https://api.github.com/user/repos"
        );
    }
}
