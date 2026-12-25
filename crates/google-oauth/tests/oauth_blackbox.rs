//! Black-box tests of the public API of `agents-google-oauth`, against a
//! local mock of Google's token and revocation endpoints.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_core::testing::agent_spec;
use agents_core::{AgentId, TenantId};
use agents_google_oauth::{
    EXPIRY_MARGIN, GoogleEndpoints, OAuthClient, OAuthError, PendingAuthorization,
    PendingAuthorizations, RefreshTokenSource, TokenCache, TokenError, pkce_pair,
};
use agents_store::testing::{TestTenantExt, register_test_agents};
use agents_store::{AgentStore, SecretString, Store};
use async_trait::async_trait;
use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};
use url::Url;

// ---------------------------------------------------------------------------
// Mock Google
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Recorded {
    content_type: Option<String>,
    raw: String,
    form: HashMap<String, String>,
}

#[derive(Default)]
struct MockState {
    token_status: Mutex<Option<StatusCode>>,
    token_body: Mutex<String>,
    token_delay: Mutex<Duration>,
    /// Return a distinct access token per call ("AT-1", "AT-2", ...).
    numbered: Mutex<bool>,
    token_calls: AtomicUsize,
    token_reqs: Mutex<Vec<Recorded>>,
    revoke_calls: AtomicUsize,
    revoke_reqs: Mutex<Vec<Recorded>>,
}

fn record(headers: &HeaderMap, body: &str) -> Recorded {
    Recorded {
        content_type: headers
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned),
        raw: body.to_owned(),
        form: url::form_urlencoded::parse(body.as_bytes())
            .into_owned()
            .collect(),
    }
}

async fn token_handler(
    State(s): State<Arc<MockState>>,
    headers: HeaderMap,
    body: String,
) -> (StatusCode, [(&'static str, &'static str); 1], String) {
    let n = s.token_calls.fetch_add(1, Ordering::SeqCst) + 1;
    s.token_reqs.lock().unwrap().push(record(&headers, &body));
    let delay = *s.token_delay.lock().unwrap();
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    let status = s.token_status.lock().unwrap().unwrap_or(StatusCode::OK);
    let reply = if *s.numbered.lock().unwrap() {
        format!(r#"{{"access_token":"AT-{n}","expires_in":3600}}"#)
    } else {
        s.token_body.lock().unwrap().clone()
    };
    (status, [("content-type", "application/json")], reply)
}

async fn revoke_handler(
    State(s): State<Arc<MockState>>,
    headers: HeaderMap,
    body: String,
) -> StatusCode {
    s.revoke_calls.fetch_add(1, Ordering::SeqCst);
    s.revoke_reqs.lock().unwrap().push(record(&headers, &body));
    StatusCode::OK
}

struct Mock {
    state: Arc<MockState>,
    endpoints: GoogleEndpoints,
}

impl Mock {
    async fn start() -> Self {
        let state = Arc::new(MockState::default());
        *state.token_body.lock().unwrap() = r#"{"access_token":"AT","expires_in":3600}"#.into();
        let app = Router::new()
            .route("/g/token", post(token_handler))
            .route("/g/revoke", post(revoke_handler))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let base = Url::parse(&format!("http://{addr}/g")).unwrap();
        Self {
            state,
            endpoints: GoogleEndpoints::under(&base),
        }
    }

    fn reply(&self, status: StatusCode, body: &str) {
        *self.state.token_status.lock().unwrap() = Some(status);
        *self.state.token_body.lock().unwrap() = body.to_owned();
    }

    fn token_calls(&self) -> usize {
        self.state.token_calls.load(Ordering::SeqCst)
    }

    fn client(&self) -> OAuthClient {
        OAuthClient::new(
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap(),
            &self.endpoints,
            "client-id-123",
            SecretString::new("client-secret-xyz"),
        )
    }
}

// ---------------------------------------------------------------------------
// Refresh-token sources
// ---------------------------------------------------------------------------

struct FixedSource {
    token: Option<String>,
    calls: AtomicUsize,
}

impl FixedSource {
    fn new(token: Option<&str>) -> Self {
        Self {
            token: token.map(str::to_owned),
            calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl RefreshTokenSource for FixedSource {
    async fn refresh_token(&self, _: &AgentStore) -> Result<Option<SecretString>, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.token.clone().map(SecretString::new))
    }
}

async fn store() -> Store {
    Store::open_in_memory().await.unwrap()
}

async fn agent(store: &Store, slug: &str) -> AgentStore {
    store.test_agent_store(&AgentId::new(slug).unwrap()).await
}

/// An agent with slug `slug` in another tenant (same slug, different tenant).
async fn agent_in(store: &Store, tenant: TenantId, slug: &str) -> AgentStore {
    let mut spec = agent_spec(slug);
    spec.tenant_id = tenant;
    spec.key = agents_core::AgentKey::derive(tenant, &spec.id);
    register_test_agents(store, std::slice::from_ref(&spec))
        .await
        .unwrap();
    store.tenant(tenant).agent(spec.key).await.unwrap()
}

fn query(url: &Url) -> Vec<(String, String)> {
    url.query_pairs().into_owned().collect()
}

fn values<'a>(q: &'a [(String, String)], key: &str) -> Vec<&'a str> {
    q.iter()
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
        .collect()
}

// ---------------------------------------------------------------------------
// Authorization URL and PKCE
// ---------------------------------------------------------------------------

#[tokio::test]
async fn authorize_url_has_required_parameters_and_exact_scope() {
    let mock = Mock::start().await;
    let oauth = mock.client();
    let redirect = Url::parse("https://agents.example/oauth/google/callback").unwrap();
    let scope = "https://www.googleapis.com/auth/calendar.app.created";
    let url = oauth.authorize_url(&redirect, &[scope], "state-abc", "challenge-xyz");

    assert_eq!(url.path(), mock.endpoints.authorize.path());
    let q = query(&url);
    assert_eq!(values(&q, "scope"), vec![scope]);
    // The scope string appears exactly once in the full URL.
    let encoded_scope: String = url::form_urlencoded::byte_serialize(scope.as_bytes()).collect();
    assert_eq!(url.as_str().matches(&encoded_scope).count(), 1, "{url}");
    assert_eq!(values(&q, "response_type"), vec!["code"]);
    assert_eq!(values(&q, "access_type"), vec!["offline"]);
    assert_eq!(values(&q, "prompt"), vec!["consent"]);
    assert_eq!(values(&q, "code_challenge_method"), vec!["S256"]);
    assert_eq!(values(&q, "code_challenge"), vec!["challenge-xyz"]);
    assert_eq!(values(&q, "state"), vec!["state-abc"]);
    assert_eq!(values(&q, "client_id"), vec!["client-id-123"]);
    assert_eq!(values(&q, "redirect_uri"), vec![redirect.as_str()]);
    assert!(values(&q, "include_granted_scopes").is_empty(), "{url}");
    assert!(!url.as_str().contains("include_granted_scopes"));
    // The client secret never goes to the browser.
    assert!(!url.as_str().contains("client-secret-xyz"));
}

#[tokio::test]
async fn authorize_url_with_drive_scope() {
    let mock = Mock::start().await;
    let oauth = mock.client();
    let redirect = Url::parse("https://agents.example/cb").unwrap();
    let scope = "https://www.googleapis.com/auth/drive.file";
    let url = oauth.authorize_url(&redirect, &[scope], "s", "c");
    let q = query(&url);
    assert_eq!(values(&q, "scope"), vec![scope]);
    assert!(!url.as_str().contains("calendar"));
}

#[test]
fn pkce_challenge_is_base64url_sha256_of_verifier() {
    let (verifier, challenge) = pkce_pair();
    let expected = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.expose().as_bytes()));
    assert_eq!(challenge, expected);
    // RFC 7636: verifier is 43..=128 unreserved characters.
    let v = verifier.expose();
    assert!((43..=128).contains(&v.len()), "verifier length {}", v.len());
    assert!(
        v.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-._~".contains(c))
    );
    assert!(!challenge.contains('=') && !challenge.contains('+') && !challenge.contains('/'));
}

#[test]
fn pkce_pairs_are_random() {
    let (v1, c1) = pkce_pair();
    let (v2, c2) = pkce_pair();
    assert_ne!(v1.expose(), v2.expose());
    assert_ne!(c1, c2);
}

// ---------------------------------------------------------------------------
// Code exchange / refresh / revoke
// ---------------------------------------------------------------------------

#[tokio::test]
async fn code_exchange_parses_tokens_and_scopes() {
    let mock = Mock::start().await;
    mock.reply(
        StatusCode::OK,
        r#"{"access_token":"AT-x","expires_in":1234,"refresh_token":"RT-x",
            "scope":"https://www.googleapis.com/auth/calendar.app.created openid","token_type":"Bearer"}"#,
    );
    let oauth = mock.client();
    let redirect = Url::parse("https://agents.example/cb").unwrap();
    let verifier = SecretString::new("verifier-value");
    let t = oauth
        .exchange_code("the-code", &verifier, &redirect)
        .await
        .unwrap();
    assert_eq!(t.access_token.expose(), "AT-x");
    assert_eq!(t.expires_in, Duration::from_secs(1234));
    assert_eq!(t.refresh_token.as_ref().unwrap().expose(), "RT-x");
    assert_eq!(
        t.scopes,
        vec![
            "https://www.googleapis.com/auth/calendar.app.created".to_owned(),
            "openid".to_owned()
        ]
    );

    let reqs = mock.state.token_reqs.lock().unwrap().clone();
    assert_eq!(reqs.len(), 1);
    let f = &reqs[0].form;
    assert_eq!(f["grant_type"], "authorization_code");
    assert_eq!(f["code"], "the-code");
    assert_eq!(f["code_verifier"], "verifier-value");
    assert_eq!(f["redirect_uri"], redirect.as_str());
    assert!(
        reqs[0]
            .content_type
            .as_deref()
            .unwrap_or("")
            .starts_with("application/x-www-form-urlencoded")
    );
}

#[tokio::test]
async fn code_exchange_defaults_when_fields_absent() {
    let mock = Mock::start().await;
    mock.reply(StatusCode::OK, r#"{"access_token":"AT-only"}"#);
    let oauth = mock.client();
    let redirect = Url::parse("https://agents.example/cb").unwrap();
    let t = oauth
        .exchange_code("c", &SecretString::new("v"), &redirect)
        .await
        .unwrap();
    assert_eq!(t.access_token.expose(), "AT-only");
    assert_eq!(t.expires_in, Duration::from_secs(3600));
    assert!(t.refresh_token.is_none());
    assert!(t.scopes.is_empty());
}

#[tokio::test]
async fn code_exchange_invalid_grant_maps_to_invalid_grant() {
    let mock = Mock::start().await;
    mock.reply(
        StatusCode::BAD_REQUEST,
        r#"{"error":"invalid_grant","error_description":"Bad Request"}"#,
    );
    let oauth = mock.client();
    let redirect = Url::parse("https://agents.example/cb").unwrap();
    let e = oauth
        .exchange_code("c", &SecretString::new("v"), &redirect)
        .await
        .err()
        .unwrap();
    assert!(matches!(e, OAuthError::InvalidGrant), "{e:?}");
}

#[tokio::test]
async fn refresh_sends_refresh_token_and_parses_response() {
    let mock = Mock::start().await;
    mock.reply(
        StatusCode::OK,
        r#"{"access_token":"AT-r","expires_in":3599}"#,
    );
    let oauth = mock.client();
    let t = oauth.refresh(&SecretString::new("RT-1")).await.unwrap();
    assert_eq!(t.access_token.expose(), "AT-r");
    assert_eq!(t.expires_in, Duration::from_secs(3599));
    assert!(t.refresh_token.is_none());
    let reqs = mock.state.token_reqs.lock().unwrap().clone();
    assert_eq!(reqs[0].form["grant_type"], "refresh_token");
    assert_eq!(reqs[0].form["refresh_token"], "RT-1");
}

#[tokio::test]
async fn refresh_invalid_grant_maps_to_invalid_grant() {
    let mock = Mock::start().await;
    mock.reply(
        StatusCode::BAD_REQUEST,
        r#"{"error":"invalid_grant","error_description":"Token has been expired or revoked."}"#,
    );
    let oauth = mock.client();
    let e = oauth.refresh(&SecretString::new("RT")).await.err().unwrap();
    assert!(matches!(e, OAuthError::InvalidGrant), "{e:?}");
}

#[tokio::test]
async fn refresh_other_error_is_not_invalid_grant() {
    let mock = Mock::start().await;
    mock.reply(
        StatusCode::UNAUTHORIZED,
        r#"{"error":"invalid_client","error_description":"Unauthorized"}"#,
    );
    let oauth = mock.client();
    let e = oauth.refresh(&SecretString::new("RT")).await.err().unwrap();
    assert!(matches!(e, OAuthError::Other(_)), "{e:?}");
    // The refresh token never leaks into the error.
    assert!(!format!("{e} {e:?}").contains("RT-"));
}

#[tokio::test]
async fn token_cache_invalid_grant_maps_to_reauthorize() {
    let mock = Mock::start().await;
    mock.reply(
        StatusCode::BAD_REQUEST,
        r#"{"error":"invalid_grant","error_description":"Token has been expired or revoked."}"#,
    );
    let oauth = mock.client();
    let s = store().await;
    let a = agent(&s, "a").await;
    let cache = TokenCache::default();
    let e = cache
        .access_token(&a, &oauth, &FixedSource::new(Some("RT")))
        .await
        .err()
        .unwrap();
    assert!(matches!(e, TokenError::Reauthorize), "{e:?}");
}

#[tokio::test]
async fn token_cache_not_connected_without_refresh_token() {
    let mock = Mock::start().await;
    let oauth = mock.client();
    let s = store().await;
    let a = agent(&s, "a").await;
    let cache = TokenCache::default();
    let e = cache
        .access_token(&a, &oauth, &FixedSource::new(None))
        .await
        .err()
        .unwrap();
    assert!(matches!(e, TokenError::NotConnected), "{e:?}");
    assert_eq!(mock.token_calls(), 0);
}

#[tokio::test]
async fn revoke_posts_token_form_encoded() {
    let mock = Mock::start().await;
    let oauth = mock.client();
    oauth
        .revoke(&SecretString::new("RT/with+special=chars&x"))
        .await
        .unwrap();
    let reqs = mock.state.revoke_reqs.lock().unwrap().clone();
    assert_eq!(reqs.len(), 1);
    assert!(
        reqs[0]
            .content_type
            .as_deref()
            .unwrap_or("")
            .starts_with("application/x-www-form-urlencoded"),
        "{:?}",
        reqs[0].content_type
    );
    assert_eq!(reqs[0].form["token"], "RT/with+special=chars&x");
    assert_eq!(reqs[0].form.len(), 1, "raw body: {}", reqs[0].raw);
    assert_eq!(mock.token_calls(), 0);
}

// ---------------------------------------------------------------------------
// Token cache
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cache_serves_cached_token_before_expiry() {
    let mock = Mock::start().await;
    let oauth = mock.client();
    let s = store().await;
    let a = agent(&s, "a").await;
    let cache = TokenCache::default();
    cache
        .put(&a, SecretString::new("AT-put"), Duration::from_secs(3600))
        .await;
    let src = FixedSource::new(Some("RT"));
    for _ in 0..3 {
        assert_eq!(
            cache.access_token(&a, &oauth, &src).await.unwrap().expose(),
            "AT-put"
        );
    }
    assert_eq!(mock.token_calls(), 0);
}

#[tokio::test]
async fn cache_refreshes_once_then_serves_refreshed() {
    let mock = Mock::start().await;
    let oauth = mock.client();
    let s = store().await;
    let a = agent(&s, "a").await;
    let cache = TokenCache::default();
    let src = FixedSource::new(Some("RT-a"));
    assert_eq!(
        cache.access_token(&a, &oauth, &src).await.unwrap().expose(),
        "AT"
    );
    assert_eq!(
        cache.access_token(&a, &oauth, &src).await.unwrap().expose(),
        "AT"
    );
    assert_eq!(mock.token_calls(), 1);
    assert_eq!(
        mock.state.token_reqs.lock().unwrap()[0].form["refresh_token"],
        "RT-a"
    );
}

#[tokio::test]
async fn cache_refreshes_near_expiry() {
    let mock = Mock::start().await;
    mock.reply(
        StatusCode::OK,
        r#"{"access_token":"AT-new","expires_in":3600}"#,
    );
    let oauth = mock.client();
    let s = store().await;
    let a = agent(&s, "a").await;
    let cache = TokenCache::default();
    // Expires within the margin: must not be served.
    let near = EXPIRY_MARGIN.saturating_sub(Duration::from_secs(1));
    cache.put(&a, SecretString::new("AT-old"), near).await;
    let src = FixedSource::new(Some("RT"));
    assert_eq!(
        cache.access_token(&a, &oauth, &src).await.unwrap().expose(),
        "AT-new"
    );
    assert_eq!(mock.token_calls(), 1);
}

#[tokio::test]
async fn cache_refreshes_when_token_from_google_is_short_lived() {
    let mock = Mock::start().await;
    // Google says 30 s, inside the margin: the next call refreshes again.
    mock.reply(
        StatusCode::OK,
        r#"{"access_token":"AT-short","expires_in":30}"#,
    );
    let oauth = mock.client();
    let s = store().await;
    let a = agent(&s, "a").await;
    let cache = TokenCache::default();
    let src = FixedSource::new(Some("RT"));
    cache.access_token(&a, &oauth, &src).await.unwrap();
    cache.access_token(&a, &oauth, &src).await.unwrap();
    assert_eq!(mock.token_calls(), 2);
}

#[tokio::test]
async fn cache_invalidate_forces_refresh() {
    let mock = Mock::start().await;
    let oauth = mock.client();
    let s = store().await;
    let a = agent(&s, "a").await;
    let cache = TokenCache::default();
    cache
        .put(&a, SecretString::new("AT-put"), Duration::from_secs(3600))
        .await;
    cache.invalidate(&a).await;
    let src = FixedSource::new(Some("RT"));
    assert_eq!(
        cache.access_token(&a, &oauth, &src).await.unwrap().expose(),
        "AT"
    );
    assert_eq!(mock.token_calls(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_callers_for_one_agent_cause_one_refresh() {
    let mock = Mock::start().await;
    *mock.state.token_delay.lock().unwrap() = Duration::from_millis(200);
    *mock.state.numbered.lock().unwrap() = true;
    let oauth = Arc::new(mock.client());
    let s = store().await;
    let a = agent(&s, "a").await;
    let cache = Arc::new(TokenCache::default());
    let src = Arc::new(FixedSource::new(Some("RT")));

    let mut handles = Vec::new();
    for _ in 0..16 {
        let (cache, oauth, src, a) = (cache.clone(), oauth.clone(), src.clone(), a.clone());
        handles.push(tokio::spawn(async move {
            cache
                .access_token(&a, &oauth, src.as_ref())
                .await
                .unwrap()
                .expose()
                .to_owned()
        }));
    }
    let mut tokens = Vec::new();
    for h in handles {
        tokens.push(h.await.unwrap());
    }
    assert_eq!(mock.token_calls(), 1);
    assert!(tokens.iter().all(|t| t == "AT-1"), "{tokens:?}");
}

#[tokio::test]
async fn different_agents_get_separate_slots() {
    let mock = Mock::start().await;
    *mock.state.numbered.lock().unwrap() = true;
    let oauth = mock.client();
    let s = store().await;
    let a = agent(&s, "a").await;
    let b = agent(&s, "b").await;
    let cache = TokenCache::default();
    let src = FixedSource::new(Some("RT"));
    let ta = cache.access_token(&a, &oauth, &src).await.unwrap();
    let tb = cache.access_token(&b, &oauth, &src).await.unwrap();
    assert_ne!(ta.expose(), tb.expose());
    assert_eq!(mock.token_calls(), 2);
    // Both now cached independently.
    assert_eq!(
        cache.access_token(&a, &oauth, &src).await.unwrap().expose(),
        ta.expose()
    );
    assert_eq!(
        cache.access_token(&b, &oauth, &src).await.unwrap().expose(),
        tb.expose()
    );
    assert_eq!(mock.token_calls(), 2);

    // Invalidating one leaves the other cached.
    cache.invalidate(&a).await;
    assert_eq!(
        cache.access_token(&b, &oauth, &src).await.unwrap().expose(),
        tb.expose()
    );
    assert_eq!(mock.token_calls(), 2);
}

#[tokio::test]
async fn same_slug_in_different_tenants_gets_separate_slots() {
    let mock = Mock::start().await;
    *mock.state.numbered.lock().unwrap() = true;
    let oauth = mock.client();
    let s = store().await;
    let t1 = agent(&s, "same").await;
    let other = TenantId::from_u128(0x0000_0000_0000_4000_8000_0000_0000_0b0b);
    let t2 = agent_in(&s, other, "same").await;
    assert_ne!(t1.tenant_id(), t2.tenant_id());

    let cache = TokenCache::default();
    cache
        .put(
            &t1,
            SecretString::new("AT-tenant1"),
            Duration::from_secs(3600),
        )
        .await;
    let src = FixedSource::new(Some("RT"));
    let tok2 = cache.access_token(&t2, &oauth, &src).await.unwrap();
    assert_ne!(tok2.expose(), "AT-tenant1");
    assert_eq!(mock.token_calls(), 1);
    assert_eq!(
        cache
            .access_token(&t1, &oauth, &src)
            .await
            .unwrap()
            .expose(),
        "AT-tenant1"
    );
    assert_eq!(mock.token_calls(), 1);
}

// ---------------------------------------------------------------------------
// Pending authorizations
// ---------------------------------------------------------------------------

fn pending(a: &AgentStore, verifier: &str) -> PendingAuthorization {
    PendingAuthorization {
        tenant: a.tenant_id(),
        agent: a.key(),
        discord_user_id: "u-1".into(),
        verifier: SecretString::new(verifier),
        return_to: None,
        calendar_name: None,
    }
}

#[tokio::test]
async fn pending_authorization_is_single_use() {
    let s = store().await;
    let a = agent(&s, "a").await;
    let p = PendingAuthorizations::new(
        PendingAuthorizations::DEFAULT_CAPACITY,
        Duration::from_secs(600),
    );
    assert_eq!(p.ttl(), Duration::from_secs(600));
    assert!(p.insert("st-1".into(), pending(&a, "ver-1")));
    assert!(p.take("unknown").is_none());
    let got = p.take("st-1").unwrap();
    assert_eq!(got.tenant, a.tenant_id());
    assert_eq!(got.agent, a.key());
    assert_eq!(got.discord_user_id, "u-1");
    assert_eq!(got.verifier.expose(), "ver-1");
    assert!(p.take("st-1").is_none(), "second take must fail");
}

#[tokio::test]
async fn pending_authorization_expires() {
    let s = store().await;
    let a = agent(&s, "a").await;
    let p = PendingAuthorizations::new(8, Duration::from_millis(100));
    assert!(p.insert("st".into(), pending(&a, "v")));
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(p.take("st").is_none());
}

#[tokio::test]
async fn pending_authorizations_bounded_and_expired_entries_freed() {
    let s = store().await;
    let a = agent(&s, "a").await;
    let p = PendingAuthorizations::new(2, Duration::from_millis(150));
    assert!(p.insert("s1".into(), pending(&a, "v")));
    assert!(p.insert("s2".into(), pending(&a, "v")));
    assert!(
        !p.insert("s3".into(), pending(&a, "v")),
        "capacity exceeded"
    );
    assert!(p.take("s3").is_none());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        p.insert("s4".into(), pending(&a, "v")),
        "expired entries freed"
    );
    assert!(p.take("s4").is_some());
}

// ---------------------------------------------------------------------------
// Secrets in Debug output
// ---------------------------------------------------------------------------

#[tokio::test]
async fn secrets_do_not_appear_in_debug_output() {
    let (verifier, _) = pkce_pair();
    assert!(!format!("{verifier:?}").contains(verifier.expose()));

    let mock = Mock::start().await;
    mock.reply(
        StatusCode::OK,
        r#"{"access_token":"SECRET-AT-123","expires_in":3600,"refresh_token":"SECRET-RT-456"}"#,
    );
    let oauth = mock.client();
    let redirect = Url::parse("https://agents.example/cb").unwrap();
    let t = oauth
        .exchange_code("c", &SecretString::new("v"), &redirect)
        .await
        .unwrap();
    let dbg = format!("{:?} {:?}", t.access_token, t.refresh_token);
    assert!(!dbg.contains("SECRET-AT-123"), "{dbg}");
    assert!(!dbg.contains("SECRET-RT-456"), "{dbg}");

    let s = store().await;
    let a = agent(&s, "a").await;
    let p = pending(&a, "SECRET-VERIFIER");
    assert!(!format!("{:?}", p.verifier).contains("SECRET-VERIFIER"));
}
