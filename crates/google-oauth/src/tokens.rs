//! Per-agent access-token cache, refreshed from the agent's stored refresh
//! token. Access tokens only ever live in this process's memory.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agents_core::{AgentKey, TenantId};
use agents_store::{AgentStore, SecretString};
use async_trait::async_trait;

use crate::{OAuthClient, OAuthError};

/// Refresh this long before Google's stated expiry.
pub const EXPIRY_MARGIN: Duration = Duration::from_secs(60);

/// Where a connector keeps an agent's refresh token (e.g. Drive's
/// `drive_credentials`, Calendar's own table).
#[async_trait]
pub trait RefreshTokenSource: Send + Sync {
    /// The agent's refresh token, `Ok(None)` when the agent has not
    /// connected. The error is a short message safe to show to the model or
    /// user (log the details in the implementation).
    async fn refresh_token(&self, agent: &AgentStore) -> Result<Option<SecretString>, String>;
}

/// Why no access token could be produced. Connectors usually map this to
/// their own error with connector-specific instructions.
#[derive(Debug, thiserror::Error)]
pub enum TokenError {
    /// No refresh token is stored for the agent.
    #[error("Google is not connected for this agent")]
    NotConnected,
    /// Google rejected the refresh token (`invalid_grant`): revoked or
    /// expired; the agent must be authorized again.
    #[error("the Google authorization for this agent was revoked or has expired")]
    Reauthorize,
    #[error("{0}")]
    Other(String),
}

struct Cached {
    token: SecretString,
    refresh_at: Instant,
}

type Slot = Arc<tokio::sync::Mutex<Option<Cached>>>;

/// One slot per agent, keyed by `(TenantId, AgentKey)`; the slot's async
/// lock serialises refreshes so concurrent calls for one agent trigger a
/// single refresh.
#[derive(Default)]
pub struct TokenCache {
    slots: Mutex<HashMap<(TenantId, AgentKey), Slot>>,
}

impl TokenCache {
    fn slot(&self, agent: &AgentStore) -> Slot {
        self.slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry((agent.tenant_id(), agent.key()))
            .or_default()
            .clone()
    }

    /// Store a freshly issued token (e.g. right after the OAuth callback).
    pub async fn put(&self, agent: &AgentStore, token: SecretString, expires_in: Duration) {
        *self.slot(agent).lock().await = Some(Cached {
            token,
            refresh_at: refresh_deadline(expires_in),
        });
    }

    /// Forget `agent`'s token (after a 401 or a disconnect).
    pub async fn invalidate(&self, agent: &AgentStore) {
        *self.slot(agent).lock().await = None;
    }

    /// A valid access token for `agent`: the cached one unless it expires
    /// within [`EXPIRY_MARGIN`], otherwise a new one minted with the refresh
    /// token from `source`.
    pub async fn access_token(
        &self,
        agent: &AgentStore,
        oauth: &OAuthClient,
        source: &dyn RefreshTokenSource,
    ) -> Result<SecretString, TokenError> {
        let slot = self.slot(agent);
        let mut cached = slot.lock().await;
        if let Some(c) = cached.as_ref()
            && Instant::now() < c.refresh_at
        {
            return Ok(c.token.clone());
        }
        let refresh_token = source
            .refresh_token(agent)
            .await
            .map_err(TokenError::Other)?
            .ok_or(TokenError::NotConnected)?;
        let fresh = oauth.refresh(&refresh_token).await.map_err(|e| match e {
            OAuthError::InvalidGrant => {
                tracing::warn!(agent = %agent.key(), "Google refresh token rejected (invalid_grant)");
                TokenError::Reauthorize
            }
            OAuthError::Other(m) => TokenError::Other(m),
        })?;
        *cached = Some(Cached {
            token: fresh.access_token.clone(),
            refresh_at: refresh_deadline(fresh.expires_in),
        });
        Ok(fresh.access_token)
    }
}

fn refresh_deadline(expires_in: Duration) -> Instant {
    Instant::now() + expires_in.saturating_sub(EXPIRY_MARGIN)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use agents_core::AgentId;
    use agents_store::Store;
    use agents_store::testing::TestTenantExt;
    use axum::http::StatusCode;

    use super::*;
    use crate::oauth::tests::Mock;

    struct Source {
        token: Option<&'static str>,
        fail: bool,
        calls: AtomicUsize,
    }

    impl Source {
        fn new(token: Option<&'static str>) -> Self {
            Self {
                token,
                fail: false,
                calls: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl RefreshTokenSource for Source {
        async fn refresh_token(&self, _: &AgentStore) -> Result<Option<SecretString>, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                return Err("cannot load the stored credential".into());
            }
            Ok(self.token.map(|t| SecretString::new(t.to_owned())))
        }
    }

    async fn setup(reply: &str) -> (Mock, OAuthClient, Store) {
        let mock = Mock::new(StatusCode::OK, reply);
        let endpoints = mock.serve().await;
        let oauth = OAuthClient::new(
            reqwest::Client::new(),
            &endpoints,
            "cid",
            SecretString::new("cs".to_owned()),
        );
        (mock, oauth, Store::open_in_memory().await.unwrap())
    }

    async fn agent(store: &Store, slug: &str) -> AgentStore {
        store.test_agent_store(&AgentId::new(slug).unwrap()).await
    }

    #[tokio::test]
    async fn refreshes_once_then_serves_from_cache() {
        let (mock, oauth, store) = setup(r#"{"access_token":"AT","expires_in":3600}"#).await;
        let a = agent(&store, "a").await;
        let src = Source::new(Some("RT"));
        let cache = TokenCache::default();
        assert_eq!(
            cache.access_token(&a, &oauth, &src).await.unwrap().expose(),
            "AT"
        );
        assert_eq!(
            cache.access_token(&a, &oauth, &src).await.unwrap().expose(),
            "AT"
        );
        assert_eq!(mock.calls(), 1);
        assert_eq!(mock.bodies.lock().unwrap()[0]["refresh_token"], "RT");

        cache.invalidate(&a).await;
        cache.access_token(&a, &oauth, &src).await.unwrap();
        assert_eq!(mock.calls(), 2);
    }

    #[tokio::test]
    async fn concurrent_callers_trigger_one_refresh() {
        let (mock, oauth, store) = setup(r#"{"access_token":"AT","expires_in":3600}"#).await;
        let a = agent(&store, "a").await;
        let src = Source::new(Some("RT"));
        let cache = TokenCache::default();
        let calls = (0..8).map(|_| cache.access_token(&a, &oauth, &src));
        for r in futures_join_all(calls).await {
            assert_eq!(r.unwrap().expose(), "AT");
        }
        assert_eq!(mock.calls(), 1);
        assert_eq!(src.calls.load(Ordering::SeqCst), 1);
    }

    /// Minimal `join_all` (no extra crates): poll every future concurrently
    /// on the current task.
    async fn futures_join_all<F: std::future::Future>(
        futs: impl Iterator<Item = F>,
    ) -> Vec<F::Output> {
        let mut set = Vec::new();
        for f in futs {
            set.push(Box::pin(f));
        }
        let mut out: Vec<Option<F::Output>> = set.iter().map(|_| None).collect();
        std::future::poll_fn(|cx| {
            let mut done = true;
            for (f, slot) in set.iter_mut().zip(out.iter_mut()) {
                if slot.is_none() {
                    match f.as_mut().poll(cx) {
                        std::task::Poll::Ready(v) => *slot = Some(v),
                        std::task::Poll::Pending => done = false,
                    }
                }
            }
            if done {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        })
        .await;
        out.into_iter().map(Option::unwrap).collect()
    }

    #[tokio::test]
    async fn tokens_within_the_margin_are_refreshed() {
        let (mock, oauth, store) = setup(r#"{"access_token":"NEW","expires_in":3600}"#).await;
        let a = agent(&store, "a").await;
        let src = Source::new(Some("RT"));
        let cache = TokenCache::default();
        cache
            .put(
                &a,
                SecretString::new("OLD".to_owned()),
                Duration::from_secs(3600),
            )
            .await;
        assert_eq!(
            cache.access_token(&a, &oauth, &src).await.unwrap().expose(),
            "OLD"
        );
        assert_eq!(mock.calls(), 0);
        // Expires in 59 s: inside the 60 s margin, so refreshed.
        cache
            .put(
                &a,
                SecretString::new("OLD".to_owned()),
                EXPIRY_MARGIN - Duration::from_secs(1),
            )
            .await;
        assert_eq!(
            cache.access_token(&a, &oauth, &src).await.unwrap().expose(),
            "NEW"
        );
        assert_eq!(mock.calls(), 1);
    }

    #[tokio::test]
    async fn slots_are_per_agent() {
        let (mock, oauth, store) = setup(r#"{"access_token":"AT","expires_in":3600}"#).await;
        let a = agent(&store, "a").await;
        let b = agent(&store, "b").await;
        let src = Source::new(Some("RT"));
        let cache = TokenCache::default();
        cache
            .put(
                &a,
                SecretString::new("A".to_owned()),
                Duration::from_secs(3600),
            )
            .await;
        assert_eq!(
            cache.access_token(&b, &oauth, &src).await.unwrap().expose(),
            "AT"
        );
        assert_eq!(
            cache.access_token(&a, &oauth, &src).await.unwrap().expose(),
            "A"
        );
        assert_eq!(mock.calls(), 1);
    }

    #[tokio::test]
    async fn missing_token_is_not_connected() {
        let (mock, oauth, store) = setup("{}").await;
        let a = agent(&store, "a").await;
        let cache = TokenCache::default();
        let r = cache.access_token(&a, &oauth, &Source::new(None)).await;
        assert!(matches!(r, Err(TokenError::NotConnected)));
        assert_eq!(mock.calls(), 0);

        let mut failing = Source::new(Some("RT"));
        failing.fail = true;
        match cache.access_token(&a, &oauth, &failing).await {
            Err(TokenError::Other(m)) => assert_eq!(m, "cannot load the stored credential"),
            _ => panic!("expected Other"),
        }
    }

    #[tokio::test]
    async fn invalid_grant_requires_reauthorization() {
        let (mock, oauth, store) = setup("").await;
        *mock.reply.lock().unwrap() = (
            StatusCode::BAD_REQUEST,
            r#"{"error":"invalid_grant"}"#.into(),
        );
        let a = agent(&store, "a").await;
        let cache = TokenCache::default();
        let r = cache
            .access_token(&a, &oauth, &Source::new(Some("RT")))
            .await;
        assert!(matches!(r, Err(TokenError::Reauthorize)));

        *mock.reply.lock().unwrap() = (StatusCode::INTERNAL_SERVER_ERROR, "{}".into());
        let r = cache
            .access_token(&a, &oauth, &Source::new(Some("RT")))
            .await;
        assert!(matches!(r, Err(TokenError::Other(_))));
    }
}
