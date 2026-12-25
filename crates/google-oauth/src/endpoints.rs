//! Google endpoints, configurable so tests can point them at a local mock.

use url::Url;

/// Google endpoints. [`Default`] points at Google's production services.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoogleEndpoints {
    /// OAuth authorization endpoint (browser redirect target).
    pub authorize: Url,
    /// OAuth token endpoint (code exchange and refresh).
    pub token: Url,
    /// OAuth token revocation endpoint.
    pub revoke: Url,
    /// Drive API v3 base, ending in `/`.
    pub drive_api: Url,
    /// Drive upload API v3 base, ending in `/`.
    pub upload_api: Url,
    /// Calendar API v3 base, ending in `/`.
    pub calendar_api: Url,
    /// Sheets API v4 base, ending in `/`.
    pub sheets_api: Url,
}

impl Default for GoogleEndpoints {
    fn default() -> Self {
        let p = |s: &str| Url::parse(s).expect("static URL");
        Self {
            authorize: p("https://accounts.google.com/o/oauth2/v2/auth"),
            token: p("https://oauth2.googleapis.com/token"),
            revoke: p("https://oauth2.googleapis.com/revoke"),
            drive_api: p("https://www.googleapis.com/drive/v3/"),
            upload_api: p("https://www.googleapis.com/upload/drive/v3/"),
            calendar_api: p("https://www.googleapis.com/calendar/v3/"),
            sheets_api: p("https://sheets.googleapis.com/v4/"),
        }
    }
}

impl GoogleEndpoints {
    /// All endpoints under one base URL (for a local mock server):
    /// `authorize`, `token`, `revoke`, `drive/v3/`, `upload/drive/v3/`,
    /// `calendar/v3/`, `sheets/v4/`.
    pub fn under(base: &Url) -> Self {
        let mut base = base.clone();
        if !base.path().ends_with('/') {
            base.set_path(&format!("{}/", base.path()));
        }
        let j = |p: &str| base.join(p).expect("relative endpoint path");
        Self {
            authorize: j("authorize"),
            token: j("token"),
            revoke: j("revoke"),
            drive_api: j("drive/v3/"),
            upload_api: j("upload/drive/v3/"),
            calendar_api: j("calendar/v3/"),
            sheets_api: j("sheets/v4/"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_under_base() {
        for base in ["http://127.0.0.1:9/g", "http://127.0.0.1:9/g/"] {
            let e = GoogleEndpoints::under(&Url::parse(base).unwrap());
            assert_eq!(e.authorize.as_str(), "http://127.0.0.1:9/g/authorize");
            assert_eq!(e.token.as_str(), "http://127.0.0.1:9/g/token");
            assert_eq!(e.revoke.as_str(), "http://127.0.0.1:9/g/revoke");
            assert_eq!(
                e.drive_api.join("files/x").unwrap().as_str(),
                "http://127.0.0.1:9/g/drive/v3/files/x"
            );
            assert_eq!(
                e.upload_api.join("files").unwrap().as_str(),
                "http://127.0.0.1:9/g/upload/drive/v3/files"
            );
            assert_eq!(
                e.calendar_api.join("calendars/c/events").unwrap().as_str(),
                "http://127.0.0.1:9/g/calendar/v3/calendars/c/events"
            );
            assert_eq!(
                e.sheets_api.join("spreadsheets/s").unwrap().as_str(),
                "http://127.0.0.1:9/g/sheets/v4/spreadsheets/s"
            );
        }
    }

    #[test]
    fn default_points_at_google() {
        let e = GoogleEndpoints::default();
        assert_eq!(e.token.as_str(), "https://oauth2.googleapis.com/token");
        assert_eq!(
            e.authorize.as_str(),
            "https://accounts.google.com/o/oauth2/v2/auth"
        );
        for api in [&e.drive_api, &e.upload_api, &e.calendar_api, &e.sheets_api] {
            assert!(api.path().ends_with('/'), "{api}");
        }
    }
}
