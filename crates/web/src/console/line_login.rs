//! LINE Login (OpenID Connect) for console sign-in and binding a LINE
//! identity (console-line-login D3; endpoints in docs/line-setup.md §8).
//!
//! The console sends the browser to [`LineLogin::authorize_url`] with a
//! single-use `state` and `nonce`; the callback exchanges the code
//! ([`LineLogin::verify_code`]) and checks the ID token with LINE's verify
//! endpoint, then checks the audience, issuer, subject and nonce itself. The
//! access token and ID token never leave [`LineLogin::verify_code`]; errors
//! carry status codes and LINE's short `error_description` only.

use agents_store::SecretString;
use serde::Deserialize;
use url::Url;

/// LINE's authorization page.
pub const LINE_AUTHORIZE_URL: &str = "https://access.line.me/oauth2/v2.1/authorize";
/// LINE's API base (token and verify endpoints).
pub const LINE_API_BASE: &str = "https://api.line.me";
/// The issuer of LINE ID tokens.
pub const LINE_ISSUER: &str = "https://access.line.me";
/// Origin of the authorization page, for the CSP `form-action` list.
pub const LINE_AUTHORIZE_ORIGIN: &str = "https://access.line.me";

/// The LINE Login channel and where to reach LINE.
#[derive(Debug, Clone)]
pub struct LineLogin {
    pub channel_id: String,
    pub channel_secret: SecretString,
    /// Normally [`LINE_AUTHORIZE_URL`].
    pub authorize_url: String,
    /// Normally [`LINE_API_BASE`]; tests point it at a mock server.
    pub api_base: String,
}

/// Who signed in, from a verified ID token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineProfile {
    /// The LINE user id (`sub`, `U` + 32 hex characters).
    pub user_id: String,
    /// The LINE display name (`name`); empty when LINE sent none.
    pub name: String,
}

/// Why LINE sign-in failed. Never contains a secret, code or token.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum LineLoginError {
    #[error("token exchange failed: HTTP {0}")]
    Token(u16),
    #[error("the token response has no id_token")]
    NoIdToken,
    /// LINE's verify endpoint rejected the ID token (expired, wrong
    /// audience or nonce, ...).
    #[error("ID token rejected: HTTP {status} {description}")]
    Rejected { status: u16, description: String },
    /// The verified token does not match this channel or this sign-in.
    #[error("ID token mismatch: {0}")]
    Mismatch(&'static str),
    #[error("LINE request failed: {0}")]
    Http(String),
}

impl LineLoginError {
    /// The token was received but did not verify (a security event), as
    /// opposed to LINE being unreachable or erroring.
    pub fn is_invalid_token(&self) -> bool {
        matches!(self, Self::Rejected { .. } | Self::Mismatch(_))
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    id_token: Option<String>,
}

#[derive(Deserialize)]
struct VerifiedClaims {
    iss: Option<String>,
    sub: Option<String>,
    aud: Option<String>,
    nonce: Option<String>,
    name: Option<String>,
}

#[derive(Deserialize)]
struct ErrorBody {
    error_description: Option<String>,
}

fn http_err(e: reqwest::Error) -> LineLoginError {
    LineLoginError::Http(e.without_url().to_string())
}

/// A LINE user id: `U` followed by 32 lowercase hex characters.
pub fn valid_line_user_id(id: &str) -> bool {
    id.len() == 33
        && id.starts_with('U')
        && id[1..]
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl LineLogin {
    pub fn new(channel_id: impl Into<String>, channel_secret: SecretString) -> Self {
        Self {
            channel_id: channel_id.into(),
            channel_secret,
            authorize_url: LINE_AUTHORIZE_URL.to_owned(),
            api_base: LINE_API_BASE.to_owned(),
        }
    }

    /// The authorization URL: scope `openid profile`, with `bot_prompt=normal`
    /// when `add_friend` (the platform runs the shared official account, so
    /// the consent screen offers adding it as a friend).
    pub fn authorize_url(
        &self,
        redirect_uri: &Url,
        state: &str,
        nonce: &str,
        add_friend: bool,
    ) -> Result<Url, url::ParseError> {
        let mut url = Url::parse(&self.authorize_url)?;
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("response_type", "code")
                .append_pair("client_id", &self.channel_id)
                .append_pair("redirect_uri", redirect_uri.as_str())
                .append_pair("state", state)
                .append_pair("scope", "openid profile")
                .append_pair("nonce", nonce);
            if add_friend {
                q.append_pair("bot_prompt", "normal");
            }
        }
        Ok(url)
    }

    /// Exchanges `code` and verifies the ID token for `nonce`. Returns the
    /// LINE user id and name.
    pub async fn verify_code(
        &self,
        http: &reqwest::Client,
        code: &str,
        redirect_uri: &Url,
        nonce: &str,
    ) -> Result<LineProfile, LineLoginError> {
        let base = self.api_base.trim_end_matches('/');
        let form = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", "authorization_code")
            .append_pair("code", code)
            .append_pair("redirect_uri", redirect_uri.as_str())
            .append_pair("client_id", &self.channel_id)
            .append_pair("client_secret", self.channel_secret.expose())
            .finish();
        let resp = http
            .post(format!("{base}/oauth2/v2.1/token"))
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(form)
            .send()
            .await
            .map_err(http_err)?;
        if !resp.status().is_success() {
            return Err(LineLoginError::Token(resp.status().as_u16()));
        }
        let token: TokenResponse = resp.json().await.map_err(http_err)?;
        let id_token = token.id_token.ok_or(LineLoginError::NoIdToken)?;

        let form = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("id_token", &id_token)
            .append_pair("client_id", &self.channel_id)
            .append_pair("nonce", nonce)
            .finish();
        drop(id_token);
        let resp = http
            .post(format!("{base}/oauth2/v2.1/verify"))
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(form)
            .send()
            .await
            .map_err(http_err)?;
        let status = resp.status().as_u16();
        if !resp.status().is_success() {
            // LINE answers with a JSON object; keep only its short reason.
            let description = resp
                .json::<ErrorBody>()
                .await
                .ok()
                .and_then(|b| b.error_description)
                .unwrap_or_default()
                .chars()
                .take(80)
                .collect();
            return Err(LineLoginError::Rejected {
                status,
                description,
            });
        }
        let claims: VerifiedClaims = resp.json().await.map_err(http_err)?;
        if claims.aud.as_deref() != Some(self.channel_id.as_str()) {
            return Err(LineLoginError::Mismatch("audience"));
        }
        if claims.iss.as_deref() != Some(LINE_ISSUER) {
            return Err(LineLoginError::Mismatch("issuer"));
        }
        if claims.nonce.as_deref() != Some(nonce) {
            return Err(LineLoginError::Mismatch("nonce"));
        }
        let user_id = claims.sub.unwrap_or_default();
        if !valid_line_user_id(&user_id) {
            return Err(LineLoginError::Mismatch("subject"));
        }
        Ok(LineProfile {
            user_id,
            name: claims.name.unwrap_or_default(),
        })
    }
}

#[cfg(test)]
pub(crate) mod mock {
    //! A fake LINE token and verify endpoint for tests.

    use std::sync::{Arc, Mutex};

    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::response::{IntoResponse, Response};
    use axum::{Form, Json, Router};
    use serde_json::json;

    /// What the fake LINE returns, and what it received.
    #[derive(Clone, Default)]
    pub(crate) struct MockLine(pub Arc<Mutex<MockLineState>>);

    #[derive(Default)]
    pub(crate) struct MockLineState {
        /// Status of the token endpoint (200 when 0).
        pub token_status: u16,
        /// Omit `id_token` from the token response.
        pub no_id_token: bool,
        /// Verify endpoint: error `(status, description)` instead of claims.
        pub verify_error: Option<(u16, &'static str)>,
        /// Claims overrides (defaults: the request's channel and nonce).
        pub sub: Option<String>,
        pub name: Option<String>,
        pub aud: Option<String>,
        pub iss: Option<String>,
        pub nonce: Option<String>,
        /// Last token request form and verify request form.
        pub token_form: Vec<(String, String)>,
        pub verify_form: Vec<(String, String)>,
    }

    pub(crate) const USER: &str = "U0123456789abcdef0123456789abcdef";

    async fn token(State(m): State<MockLine>, Form(form): Form<Vec<(String, String)>>) -> Response {
        let mut s = m.0.lock().unwrap();
        s.token_form = form;
        if s.token_status != 0 && s.token_status != 200 {
            return StatusCode::from_u16(s.token_status)
                .unwrap()
                .into_response();
        }
        let mut body = json!({
            "access_token": "at", "expires_in": 2592000, "token_type": "Bearer",
            "refresh_token": "rt", "scope": "openid profile"
        });
        if !s.no_id_token {
            body["id_token"] = json!("the.id.token");
        }
        Json(body).into_response()
    }

    async fn verify(
        State(m): State<MockLine>,
        Form(form): Form<Vec<(String, String)>>,
    ) -> Response {
        let mut s = m.0.lock().unwrap();
        let get = |k: &str| {
            form.iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.clone())
                .unwrap_or_default()
        };
        let (client_id, nonce) = (get("client_id"), get("nonce"));
        s.verify_form = form;
        if let Some((status, description)) = s.verify_error {
            return (
                StatusCode::from_u16(status).unwrap(),
                Json(json!({ "error": "invalid_request", "error_description": description })),
            )
                .into_response();
        }
        Json(json!({
            "iss": s.iss.clone().unwrap_or_else(|| "https://access.line.me".into()),
            "sub": s.sub.clone().unwrap_or_else(|| USER.into()),
            "aud": s.aud.clone().unwrap_or(client_id),
            "exp": 4_000_000_000u64,
            "iat": 1_700_000_000u64,
            "nonce": s.nonce.clone().unwrap_or(nonce),
            "amr": ["pwd"],
            "name": s.name.clone().unwrap_or_else(|| "Fang".into()),
        }))
        .into_response()
    }

    /// Serves the fake LINE API; returns its base URL.
    pub(crate) async fn spawn(m: MockLine) -> String {
        let app = Router::new()
            .route("/oauth2/v2.1/token", axum::routing::post(token))
            .route("/oauth2/v2.1/verify", axum::routing::post(verify))
            .with_state(m);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}")
    }
}

#[cfg(test)]
mod tests {
    use super::mock::{MockLine, USER, spawn};
    use super::*;

    async fn client(m: &MockLine) -> LineLogin {
        let mut ll = LineLogin::new("2012705641", SecretString::new("chan-secret"));
        ll.api_base = spawn(m.clone()).await;
        ll
    }

    fn redirect() -> Url {
        Url::parse("https://agents.example/console/auth/line/callback").unwrap()
    }

    #[test]
    fn authorize_url_has_scope_state_nonce_and_optional_bot_prompt() {
        let ll = LineLogin::new("2012705641", SecretString::new("s"));
        let url = ll.authorize_url(&redirect(), "st", "nn", true).unwrap();
        assert!(url.as_str().starts_with(LINE_AUTHORIZE_URL));
        let q: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(q["response_type"], "code");
        assert_eq!(q["client_id"], "2012705641");
        assert_eq!(q["redirect_uri"], redirect().as_str());
        assert_eq!(q["state"], "st");
        assert_eq!(q["nonce"], "nn");
        assert_eq!(q["scope"], "openid profile");
        assert_eq!(q["bot_prompt"], "normal");
        // The channel secret never goes to the browser.
        assert!(!q.contains_key("client_secret"));
        let url = ll.authorize_url(&redirect(), "st", "nn", false).unwrap();
        assert!(!url.query_pairs().any(|(k, _)| k == "bot_prompt"));
    }

    #[tokio::test]
    async fn verified_code_returns_the_line_user() {
        let m = MockLine::default();
        let ll = client(&m).await;
        let http = reqwest::Client::new();
        let p = ll
            .verify_code(&http, "c0de", &redirect(), "nonce-1")
            .await
            .unwrap();
        assert_eq!(
            p,
            LineProfile {
                user_id: USER.into(),
                name: "Fang".into()
            }
        );
        let s = m.0.lock().unwrap();
        let tf: std::collections::HashMap<_, _> = s.token_form.iter().cloned().collect();
        assert_eq!(tf["grant_type"], "authorization_code");
        assert_eq!(tf["code"], "c0de");
        assert_eq!(tf["redirect_uri"], redirect().as_str());
        assert_eq!(tf["client_secret"], "chan-secret");
        let vf: std::collections::HashMap<_, _> = s.verify_form.iter().cloned().collect();
        assert_eq!(vf["id_token"], "the.id.token");
        assert_eq!(vf["client_id"], "2012705641");
        assert_eq!(vf["nonce"], "nonce-1");
    }

    #[tokio::test]
    async fn every_failure_is_reported_without_secrets() {
        type Setup = fn(&mut super::mock::MockLineState);
        type Check = fn(&LineLoginError) -> bool;
        let cases: [(Setup, Check); 8] = [
            (
                |s| s.token_status = 400,
                |e| *e == LineLoginError::Token(400),
            ),
            (
                |s| s.no_id_token = true,
                |e| *e == LineLoginError::NoIdToken,
            ),
            (
                |s| s.verify_error = Some((400, "IdToken expired.")),
                |e| matches!(e, LineLoginError::Rejected { status: 400, description } if description == "IdToken expired."),
            ),
            (
                |s| s.verify_error = Some((400, "Invalid IdToken Nonce.")),
                |e| e.is_invalid_token(),
            ),
            (
                |s| s.aud = Some("999".into()),
                |e| *e == LineLoginError::Mismatch("audience"),
            ),
            (
                |s| s.iss = Some("https://evil.example".into()),
                |e| *e == LineLoginError::Mismatch("issuer"),
            ),
            (
                |s| s.nonce = Some("other".into()),
                |e| *e == LineLoginError::Mismatch("nonce"),
            ),
            (
                |s| s.sub = Some("not-a-line-id".into()),
                |e| *e == LineLoginError::Mismatch("subject"),
            ),
        ];
        let http = reqwest::Client::new();
        for (i, (setup, check)) in cases.into_iter().enumerate() {
            let m = MockLine::default();
            setup(&mut m.0.lock().unwrap());
            let ll = client(&m).await;
            let err = ll
                .verify_code(&http, "c0de", &redirect(), "nonce-1")
                .await
                .unwrap_err();
            assert!(check(&err), "case {i}: {err:?}");
            let text = format!("{err} {err:?}");
            for secret in ["chan-secret", "c0de", "the.id.token", "nonce-1"] {
                assert!(!text.contains(secret), "case {i} leaks {secret}: {text}");
            }
        }
    }

    #[tokio::test]
    async fn unreachable_line_is_an_http_error() {
        let mut ll = LineLogin::new("1", SecretString::new("s"));
        ll.api_base = "http://127.0.0.1:9".into();
        let err = ll
            .verify_code(&reqwest::Client::new(), "c", &redirect(), "n")
            .await
            .unwrap_err();
        assert!(matches!(err, LineLoginError::Http(_)), "{err:?}");
        assert!(!err.is_invalid_token());
    }

    #[test]
    fn line_user_ids() {
        assert!(valid_line_user_id(USER));
        for bad in [
            "",
            "U123",
            "u0123456789abcdef0123456789abcdef",
            "U0123456789ABCDEF0123456789ABCDEF",
        ] {
            assert!(!valid_line_user_id(bad), "{bad}");
        }
    }
}
