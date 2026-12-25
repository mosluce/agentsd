//! Settings derived from the platform configuration, plus the Google
//! endpoints (configurable so tests can point them at a local mock).

use std::time::Duration;

use agents_core::config::{Config, Secrets};
use agents_store::{MasterKey, SecretString};
use url::Url;

pub use agents_google_oauth::GoogleEndpoints;

/// Connector id, as used in agent configuration.
pub const CONNECTOR_ID: &str = "gdrive";

/// The only OAuth scope ever requested: access to files the user picked or
/// the app created.
pub const DRIVE_FILE_SCOPE: &str = "https://www.googleapis.com/auth/drive.file";

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("invalid Google Drive settings: {0}")]
    Invalid(String),
}

/// Everything the integration needs. `Debug` never prints secrets.
#[derive(Debug, Clone)]
pub struct GdriveSettings {
    /// Public HTTPS base URL of the platform (OAuth redirect, Picker page).
    pub public_url: Url,
    pub client_id: String,
    pub client_secret: SecretString,
    /// Browser API key for the Picker.
    pub api_key: String,
    /// Google Cloud project number for `Picker.setAppId`.
    pub project_number: String,
    /// HMAC key for signed links.
    pub link_signing_key: SecretString,
    /// Encrypts stored refresh tokens.
    pub master_key: MasterKey,
    pub endpoints: GoogleEndpoints,
    /// Lifetime of `/drive connect` and `/drive pick` links (D8: 10 minutes).
    pub link_ttl: Duration,
    /// Largest file `read_file` returns and `create_file`/`update_file` accept.
    pub max_file_bytes: usize,
    /// Most characters (Unicode scalar values, row-number prefixes included,
    /// summary excluded) one `read_file` result returns (gdrive-scoped-reads
    /// D5); only whole rows/lines are returned.
    pub max_read_chars: usize,
    /// Timeout of each request to Google.
    pub http_timeout: Duration,
}

impl GdriveSettings {
    pub const DEFAULT_LINK_TTL: Duration = Duration::from_secs(10 * 60);
    pub const DEFAULT_MAX_FILE_BYTES: usize = 5 * 1024 * 1024;
    pub const DEFAULT_MAX_READ_CHARS: usize = 20_000;
    pub const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(60);

    /// Build settings from the platform config. Returns `Ok(None)` when no
    /// `[google]` section is configured.
    ///
    /// The link signing key is used as raw bytes of
    /// `AGENTS_LINK_SIGNING_KEY` (HMAC accepts keys of any length).
    pub fn from_config(config: &Config, secrets: &Secrets) -> Result<Option<Self>, SettingsError> {
        let Some(google) = &config.google else {
            return Ok(None);
        };
        let client_secret = secrets.google_client_secret.clone().ok_or_else(|| {
            SettingsError::Invalid(format!("{} is not set", Secrets::GOOGLE_CLIENT_SECRET))
        })?;
        let master_key = MasterKey::from_base64(&secrets.master_key)
            .map_err(|e| SettingsError::Invalid(format!("{}: {e}", Secrets::MASTER_KEY)))?;
        Ok(Some(Self {
            public_url: config.public_url.clone(),
            client_id: google.client_id.clone(),
            client_secret: SecretString::new(client_secret),
            api_key: google.api_key.clone(),
            project_number: google.project_number.clone(),
            link_signing_key: SecretString::new(secrets.link_signing_key.clone()),
            master_key,
            endpoints: GoogleEndpoints::default(),
            link_ttl: Self::DEFAULT_LINK_TTL,
            max_file_bytes: Self::DEFAULT_MAX_FILE_BYTES,
            max_read_chars: Self::DEFAULT_MAX_READ_CHARS,
            http_timeout: Self::DEFAULT_HTTP_TIMEOUT,
        }))
    }

    /// Absolute public URL for a route path such as `/drive/callback`,
    /// honouring a path prefix in `public_url`.
    pub(crate) fn public(&self, path: &str) -> Url {
        let mut base = self.public_url.clone();
        if !base.path().ends_with('/') {
            base.set_path(&format!("{}/", base.path()));
        }
        base.join(path.trim_start_matches('/'))
            .expect("route paths are valid relative URLs")
    }

    pub(crate) fn redirect_uri(&self) -> Url {
        self.public(crate::web::CALLBACK_PATH)
    }

    pub(crate) fn link_key(&self) -> &[u8] {
        self.link_signing_key.expose().as_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_config_builds_settings() {
        let text = r#"
data_dir = "/tmp/x"
public_url = "https://agents.example.com/base"
[runtime_image]
image = "i:1"
[model_provider]
kind = "anthropic"
model = "claude-opus-5-5"
[model_provider.price]
input_per_mtok_micros = 4000000
output_per_mtok_micros = 20000000
cache_write_per_mtok_micros = 5000000
cache_read_per_mtok_micros = 200000
[google]
client_id = "cid"
api_key = "key"
project_number = "42"
"#;
        let config = Config::parse(text).unwrap();
        let secrets = Secrets {
            discord_client_secret: None,
            google_client_secret: Some("SECRET-CS".into()),
            master_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into(),
            link_signing_key: "SECRET-LINK".into(),
        };
        let s = GdriveSettings::from_config(&config, &secrets)
            .unwrap()
            .unwrap();
        assert_eq!(s.link_ttl, Duration::from_secs(600));
        assert_eq!(s.max_read_chars, 20_000);
        assert_eq!(s.max_file_bytes, 5 * 1024 * 1024);
        assert_eq!(
            s.redirect_uri().as_str(),
            "https://agents.example.com/base/drive/callback"
        );
        let dbg = format!("{s:?}");
        assert!(!dbg.contains("SECRET-"), "{dbg}");
    }
}
