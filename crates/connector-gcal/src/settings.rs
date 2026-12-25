//! Settings derived from the platform configuration (design D7), plus the
//! Google endpoints (configurable so tests can point them at a local mock).

use std::time::Duration;

use agents_core::config::{Config, Secrets};
use agents_store::{MasterKey, SecretString};
use url::Url;

pub use agents_google_oauth::GoogleEndpoints;

/// Connector id, as used in agent configuration.
pub const CONNECTOR_ID: &str = "gcal";

/// The only OAuth scope ever requested: create secondary calendars and
/// manage the calendars (and their events) this app created.
pub const CALENDAR_APP_CREATED_SCOPE: &str = "https://www.googleapis.com/auth/calendar.app.created";

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("invalid Google Calendar settings: {0}")]
    Invalid(String),
}

/// Everything the integration needs. `Debug` never prints secrets.
#[derive(Debug, Clone)]
pub struct GcalSettings {
    /// Public HTTPS base URL of the platform (OAuth redirect).
    pub public_url: Url,
    pub client_id: String,
    pub client_secret: SecretString,
    /// HMAC key for signed links.
    pub link_signing_key: SecretString,
    /// Encrypts stored refresh tokens.
    pub master_key: MasterKey,
    pub endpoints: GoogleEndpoints,
    /// Lifetime of `/calendar connect` links (10 minutes, as for Drive).
    pub link_ttl: Duration,
    /// IANA time zone of newly created agent calendars (and the default
    /// for event times), from `[google] calendar_time_zone`.
    pub default_time_zone: String,
    /// Timeout of each request to Google.
    pub http_timeout: Duration,
}

impl GcalSettings {
    pub const DEFAULT_LINK_TTL: Duration = Duration::from_secs(10 * 60);
    pub const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(60);

    /// Build settings from the platform config. Returns `Ok(None)` unless a
    /// `[google]` section is configured **and** it sets `calendar = true`.
    ///
    /// The link signing key is used as raw bytes of
    /// `AGENTS_LINK_SIGNING_KEY` (HMAC accepts keys of any length).
    pub fn from_config(config: &Config, secrets: &Secrets) -> Result<Option<Self>, SettingsError> {
        let Some(google) = &config.google else {
            return Ok(None);
        };
        if !google.calendar {
            return Ok(None);
        }
        let client_secret = secrets.google_client_secret.clone().ok_or_else(|| {
            SettingsError::Invalid(format!("{} is not set", Secrets::GOOGLE_CLIENT_SECRET))
        })?;
        let master_key = MasterKey::from_base64(&secrets.master_key)
            .map_err(|e| SettingsError::Invalid(format!("{}: {e}", Secrets::MASTER_KEY)))?;
        let tz = google.calendar_time_zone();
        if tz.parse::<chrono_tz::Tz>().is_err() {
            return Err(SettingsError::Invalid(format!(
                "calendar_time_zone \"{tz}\" is not a valid IANA time zone"
            )));
        }
        Ok(Some(Self {
            public_url: config.public_url.clone(),
            client_id: google.client_id.clone(),
            client_secret: SecretString::new(client_secret),
            link_signing_key: SecretString::new(secrets.link_signing_key.clone()),
            master_key,
            endpoints: GoogleEndpoints::default(),
            link_ttl: Self::DEFAULT_LINK_TTL,
            default_time_zone: tz.to_owned(),
            http_timeout: Self::DEFAULT_HTTP_TIMEOUT,
        }))
    }

    /// Absolute public URL for a route path such as `/calendar/callback`,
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

    const BASE: &str = r#"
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
"#;

    fn secrets() -> Secrets {
        Secrets {
            discord_client_secret: None,
            google_client_secret: Some("SECRET-CS".into()),
            master_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into(),
            link_signing_key: "SECRET-LINK".into(),
        }
    }

    fn google(extra: &str) -> String {
        format!(
            "{BASE}[google]\nclient_id = \"cid\"\napi_key = \"key\"\nproject_number = \"42\"\n{extra}"
        )
    }

    #[test]
    fn none_without_google_section() {
        let config = Config::parse(BASE).unwrap();
        assert!(
            GcalSettings::from_config(&config, &secrets())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn none_when_calendar_is_off() {
        let config = Config::parse(&google("")).unwrap();
        assert!(
            GcalSettings::from_config(&config, &secrets())
                .unwrap()
                .is_none()
        );
        let config = Config::parse(&google("calendar = false\n")).unwrap();
        assert!(
            GcalSettings::from_config(&config, &secrets())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn from_config_builds_settings() {
        let config = Config::parse(&google(
            "calendar = true\ncalendar_time_zone = \"Asia/Taipei\"\n",
        ))
        .unwrap();
        let s = GcalSettings::from_config(&config, &secrets())
            .unwrap()
            .unwrap();
        assert_eq!(s.link_ttl, Duration::from_secs(600));
        assert_eq!(s.default_time_zone, "Asia/Taipei");
        assert_eq!(s.client_id, "cid");
        assert_eq!(
            s.redirect_uri().as_str(),
            "https://agents.example.com/base/calendar/callback"
        );
        assert_eq!(s.endpoints, GoogleEndpoints::default());
        let dbg = format!("{s:?}");
        assert!(!dbg.contains("SECRET-"), "{dbg}");
    }

    #[test]
    fn default_zone_is_utc() {
        let config = Config::parse(&google("calendar = true\n")).unwrap();
        let s = GcalSettings::from_config(&config, &secrets())
            .unwrap()
            .unwrap();
        assert_eq!(s.default_time_zone, "UTC");
    }

    #[test]
    fn client_secret_required() {
        let config = Config::parse(&google("calendar = true\n")).unwrap();
        let mut sec = secrets();
        sec.google_client_secret = None;
        assert!(GcalSettings::from_config(&config, &sec).is_err());
    }
}
