//! Google OAuth 2.0: authorization URL with PKCE, code exchange, refresh and
//! revocation.

use std::time::Duration;

use agents_store::SecretString;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use url::Url;
use url::form_urlencoded;

use crate::GoogleEndpoints;

/// A failed OAuth request.
#[derive(Debug, thiserror::Error)]
pub enum OAuthError {
    /// The refresh token (or code) was revoked, expired or already used.
    #[error("the Google authorization was revoked or has expired")]
    InvalidGrant,
    #[error("Google OAuth request failed: {0}")]
    Other(String),
}

/// Tokens returned by the token endpoint.
pub struct TokenResponse {
    pub access_token: SecretString,
    /// Lifetime of `access_token` (3600 s when Google does not say).
    pub expires_in: Duration,
    /// Present on a code exchange with offline access; usually absent on a
    /// refresh.
    pub refresh_token: Option<SecretString>,
    /// Granted scopes (empty when Google does not list them).
    pub scopes: Vec<String>,
}

#[derive(Deserialize)]
struct RawToken {
    access_token: String,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    scope: Option<String>,
}

#[derive(Deserialize)]
struct RawError {
    #[serde(default)]
    error: String,
    #[serde(default)]
    error_description: Option<String>,
}

/// A fresh PKCE verifier (256 random bits, base64url) and its S256 challenge.
pub fn pkce_pair() -> (SecretString, String) {
    let verifier = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    (SecretString::new(verifier), challenge)
}

/// Client of Google's OAuth authorization, token and revocation endpoints
/// for one OAuth client (client id + secret).
pub struct OAuthClient {
    http: reqwest::Client,
    authorize: Url,
    token: Url,
    revoke: Url,
    client_id: String,
    client_secret: SecretString,
}

impl OAuthClient {
    /// `http` should not follow redirects and should have a timeout.
    pub fn new(
        http: reqwest::Client,
        endpoints: &GoogleEndpoints,
        client_id: impl Into<String>,
        client_secret: SecretString,
    ) -> Self {
        Self {
            http,
            authorize: endpoints.authorize.clone(),
            token: endpoints.token.clone(),
            revoke: endpoints.revoke.clone(),
            client_id: client_id.into(),
            client_secret,
        }
    }

    /// Authorization-code URL with PKCE (S256), offline access and forced
    /// consent (so Google always returns a refresh token), requesting exactly
    /// `scopes` (space-separated). `include_granted_scopes` is never sent, so
    /// a grant never silently widens to scopes approved earlier.
    pub fn authorize_url(
        &self,
        redirect_uri: &Url,
        scopes: &[&str],
        state: &str,
        challenge: &str,
    ) -> Url {
        let mut url = self.authorize.clone();
        url.query_pairs_mut()
            .append_pair("client_id", &self.client_id)
            .append_pair("redirect_uri", redirect_uri.as_str())
            .append_pair("response_type", "code")
            .append_pair("scope", &scopes.join(" "))
            .append_pair("access_type", "offline")
            .append_pair("prompt", "consent")
            .append_pair("code_challenge", challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", state);
        url
    }

    /// Exchange an authorization code (with its PKCE verifier).
    pub async fn exchange_code(
        &self,
        code: &str,
        verifier: &SecretString,
        redirect_uri: &Url,
    ) -> Result<TokenResponse, OAuthError> {
        self.token_request(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("code_verifier", verifier.expose()),
            ("redirect_uri", redirect_uri.as_str()),
        ])
        .await
    }

    /// Mint a new access token from a refresh token.
    pub async fn refresh(&self, refresh_token: &SecretString) -> Result<TokenResponse, OAuthError> {
        self.token_request(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token.expose()),
        ])
        .await
    }

    /// Revoke a token (revoking the refresh token ends the whole grant).
    pub async fn revoke(&self, token: &SecretString) -> Result<(), OAuthError> {
        let resp = self
            .http
            .post(self.revoke.clone())
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(form(&[("token", token.expose())]))
            .send()
            .await
            .map_err(|e| OAuthError::Other(transport(&e)))?;
        if resp.status().is_success() {
            return Ok(());
        }
        let status = resp.status();
        let err = resp.json::<RawError>().await.ok();
        Err(OAuthError::Other(match err {
            Some(e) => format!("revocation returned {status}: {}", e.error),
            None => format!("revocation returned {status}"),
        }))
    }

    async fn token_request(&self, params: &[(&str, &str)]) -> Result<TokenResponse, OAuthError> {
        let mut all = vec![
            ("client_id", self.client_id.as_str()),
            ("client_secret", self.client_secret.expose()),
        ];
        all.extend_from_slice(params);
        let resp = self
            .http
            .post(self.token.clone())
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(form(&all))
            .send()
            .await
            .map_err(|e| OAuthError::Other(transport(&e)))?;
        let status = resp.status();
        if !status.is_success() {
            let err = resp.json::<RawError>().await.ok();
            return Err(match err {
                Some(e) if e.error == "invalid_grant" => OAuthError::InvalidGrant,
                Some(e) => OAuthError::Other(format!(
                    "token endpoint returned {status}: {}{}",
                    e.error,
                    e.error_description
                        .map(|d| format!(" ({d})"))
                        .unwrap_or_default()
                )),
                None => OAuthError::Other(format!("token endpoint returned {status}")),
            });
        }
        let raw: RawToken = resp
            .json()
            .await
            .map_err(|_| OAuthError::Other("malformed token response".into()))?;
        Ok(TokenResponse {
            access_token: SecretString::new(raw.access_token),
            expires_in: Duration::from_secs(raw.expires_in.unwrap_or(3600)),
            refresh_token: raw.refresh_token.map(SecretString::new),
            scopes: raw
                .scope
                .unwrap_or_default()
                .split_whitespace()
                .map(str::to_owned)
                .collect(),
        })
    }
}

fn form(pairs: &[(&str, &str)]) -> String {
    form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs)
        .finish()
}

/// Describe a transport error without its URL (which never holds secrets
/// here, but keep messages short and uniform).
pub fn transport(e: &reqwest::Error) -> String {
    let kind = if e.is_timeout() {
        "timed out"
    } else if e.is_connect() {
        "connection failed"
    } else {
        "request failed"
    };
    format!("Google {kind}")
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::response::{IntoResponse, Response};
    use axum::routing::post;

    use super::*;

    #[test]
    fn pkce_challenge_is_s256_of_verifier() {
        let (v, c) = pkce_pair();
        assert_eq!(v.expose().len(), 43);
        assert_eq!(c, URL_SAFE_NO_PAD.encode(Sha256::digest(v.expose())));
        let (v2, _) = pkce_pair();
        assert_ne!(v, v2);
    }

    fn client(endpoints: &GoogleEndpoints) -> OAuthClient {
        OAuthClient::new(
            reqwest::Client::new(),
            endpoints,
            "cid",
            SecretString::new("csecret".to_owned()),
        )
    }

    fn query(url: &Url) -> HashMap<String, String> {
        url.query_pairs().into_owned().collect()
    }

    #[test]
    fn authorize_url_requests_exactly_the_given_scopes() {
        let c = client(&GoogleEndpoints::default());
        let redirect = Url::parse("https://p.example/cb").unwrap();
        let url = c.authorize_url(&redirect, &["scope-a"], "st", "ch");
        assert!(
            url.as_str()
                .starts_with("https://accounts.google.com/o/oauth2/v2/auth?")
        );
        let q = query(&url);
        assert_eq!(q["scope"], "scope-a");
        assert_eq!(q["client_id"], "cid");
        assert_eq!(q["redirect_uri"], "https://p.example/cb");
        assert_eq!(q["response_type"], "code");
        assert_eq!(q["access_type"], "offline");
        assert_eq!(q["prompt"], "consent");
        assert_eq!(q["code_challenge"], "ch");
        assert_eq!(q["code_challenge_method"], "S256");
        assert_eq!(q["state"], "st");
        assert!(!q.contains_key("include_granted_scopes"));
        assert!(!q.contains_key("client_secret"));
        assert!(!url.as_str().contains("csecret"));

        let url = c.authorize_url(&redirect, &["scope-a", "scope-b"], "st", "ch");
        assert_eq!(query(&url)["scope"], "scope-a scope-b");
    }

    /// A mock token/revoke endpoint: records request bodies and replies with
    /// a canned (status, body).
    #[derive(Clone)]
    pub(crate) struct Mock {
        pub(crate) bodies: Arc<Mutex<Vec<HashMap<String, String>>>>,
        pub(crate) reply: Arc<Mutex<(StatusCode, String)>>,
    }

    impl Mock {
        pub(crate) fn new(status: StatusCode, body: &str) -> Self {
            Self {
                bodies: Arc::default(),
                reply: Arc::new(Mutex::new((status, body.to_owned()))),
            }
        }

        pub(crate) fn calls(&self) -> usize {
            self.bodies.lock().unwrap().len()
        }

        /// Serve on a local port; returns endpoints under it.
        pub(crate) async fn serve(&self) -> GoogleEndpoints {
            async fn handle(State(m): State<Mock>, body: String) -> Response {
                m.bodies.lock().unwrap().push(
                    form_urlencoded::parse(body.as_bytes())
                        .into_owned()
                        .collect(),
                );
                // Give concurrent callers a chance to pile up.
                tokio::time::sleep(Duration::from_millis(20)).await;
                let (status, body) = m.reply.lock().unwrap().clone();
                (
                    status,
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    body,
                )
                    .into_response()
            }
            let app = Router::new()
                .route("/token", post(handle))
                .route("/revoke", post(handle))
                .with_state(self.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            GoogleEndpoints::under(&Url::parse(&format!("http://{addr}/")).unwrap())
        }
    }

    #[tokio::test]
    async fn exchange_code_sends_verifier_and_parses_tokens() {
        let mock = Mock::new(
            StatusCode::OK,
            r#"{"access_token":"AT","expires_in":120,"refresh_token":"RT","scope":"s1 s2"}"#,
        );
        let c = client(&mock.serve().await);
        let redirect = Url::parse("https://p.example/cb").unwrap();
        let t = c
            .exchange_code("CODE", &SecretString::new("VER".to_owned()), &redirect)
            .await
            .unwrap();
        assert_eq!(t.access_token.expose(), "AT");
        assert_eq!(t.expires_in, Duration::from_secs(120));
        assert_eq!(t.refresh_token.unwrap().expose(), "RT");
        assert_eq!(t.scopes, ["s1", "s2"]);
        let body = mock.bodies.lock().unwrap()[0].clone();
        assert_eq!(body["grant_type"], "authorization_code");
        assert_eq!(body["code"], "CODE");
        assert_eq!(body["code_verifier"], "VER");
        assert_eq!(body["redirect_uri"], "https://p.example/cb");
        assert_eq!(body["client_id"], "cid");
        assert_eq!(body["client_secret"], "csecret");
    }

    #[tokio::test]
    async fn refresh_defaults_and_errors() {
        let mock = Mock::new(StatusCode::OK, r#"{"access_token":"AT2"}"#);
        let c = client(&mock.serve().await);
        let rt = SecretString::new("RT".to_owned());
        let t = c.refresh(&rt).await.unwrap();
        assert_eq!(t.expires_in, Duration::from_secs(3600));
        assert!(t.refresh_token.is_none());
        assert!(t.scopes.is_empty());
        let body = mock.bodies.lock().unwrap()[0].clone();
        assert_eq!(body["grant_type"], "refresh_token");
        assert_eq!(body["refresh_token"], "RT");

        *mock.reply.lock().unwrap() = (
            StatusCode::BAD_REQUEST,
            r#"{"error":"invalid_grant","error_description":"Token has been revoked."}"#.into(),
        );
        assert!(matches!(
            c.refresh(&rt).await,
            Err(OAuthError::InvalidGrant)
        ));

        *mock.reply.lock().unwrap() = (
            StatusCode::UNAUTHORIZED,
            r#"{"error":"invalid_client","error_description":"bad"}"#.into(),
        );
        match c.refresh(&rt).await {
            Err(OAuthError::Other(m)) => {
                assert!(m.contains("invalid_client (bad)"), "{m}");
                assert!(!m.contains("csecret"), "{m}");
            }
            _ => panic!("expected Other"),
        }

        *mock.reply.lock().unwrap() = (StatusCode::OK, "not json".into());
        assert!(matches!(c.refresh(&rt).await, Err(OAuthError::Other(_))));
    }

    #[tokio::test]
    async fn revoke_posts_token() {
        let mock = Mock::new(StatusCode::OK, "{}");
        let c = client(&mock.serve().await);
        c.revoke(&SecretString::new("RT".to_owned())).await.unwrap();
        assert_eq!(mock.bodies.lock().unwrap()[0]["token"], "RT");

        *mock.reply.lock().unwrap() = (
            StatusCode::BAD_REQUEST,
            r#"{"error":"invalid_token"}"#.into(),
        );
        match c.revoke(&SecretString::new("RT".to_owned())).await {
            Err(OAuthError::Other(m)) => assert!(m.contains("invalid_token"), "{m}"),
            _ => panic!("expected Other"),
        }
    }

    #[tokio::test]
    async fn transport_errors_hide_the_url() {
        let endpoints =
            GoogleEndpoints::under(&Url::parse("http://127.0.0.1:9/secret-path/").unwrap());
        let c = client(&endpoints);
        match c.refresh(&SecretString::new("RT".to_owned())).await {
            Err(OAuthError::Other(m)) => {
                assert!(m.starts_with("Google "), "{m}");
                assert!(!m.contains("secret-path"), "{m}");
            }
            _ => panic!("expected Other"),
        }
    }
}
