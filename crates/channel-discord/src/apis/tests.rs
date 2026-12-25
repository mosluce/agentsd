//! [`DiscordApis`] against a fake registry and a local mock of Discord's
//! REST API: no gateway is ever opened.

use std::collections::HashMap;
use std::sync::Mutex;

use super::*;
use crate::mock_http::MockDiscord;
use crate::resolver::StaticResolver;

/// Bots by tenant; `load` fails while `broken`.
#[derive(Default)]
struct FakeRegistry {
    bots: Mutex<HashMap<TenantId, BotRecord>>,
    broken: AtomicBool,
}

impl FakeRegistry {
    fn put(&self, tenant: TenantId, token: &str, tenant_status: TenantStatus, bot: BotStatus) {
        self.bots.lock().unwrap().insert(
            tenant,
            BotRecord {
                tenant_status,
                bot_status: bot,
                token: SecretString::new(token),
            },
        );
    }

    fn remove(&self, tenant: TenantId) {
        self.bots.lock().unwrap().remove(&tenant);
    }
}

#[async_trait]
impl BotRegistry for FakeRegistry {
    async fn tenants_with_bot(&self) -> Result<Vec<TenantId>, BackendError> {
        Ok(self.bots.lock().unwrap().keys().copied().collect())
    }
    async fn load(&self, tenant: TenantId) -> Result<Option<BotRecord>, BackendError> {
        if self.broken.load(Ordering::SeqCst) {
            return Err(BackendError("db down".into()));
        }
        Ok(self.bots.lock().unwrap().get(&tenant).cloned())
    }
    async fn allowed_guilds(&self, _: TenantId) -> Result<Vec<String>, BackendError> {
        Ok(Vec::new())
    }
    async fn set_status(&self, _: TenantId, _: BotStatus) -> Result<(), BackendError> {
        Ok(())
    }
}

/// Claims: guild id → tenant.
#[derive(Default)]
struct FakeClaims(Mutex<HashMap<String, TenantId>>);

#[async_trait]
impl SharedClaims for FakeClaims {
    async fn claims(&self) -> Result<Vec<(String, TenantId)>, BackendError> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|(g, t)| (g.clone(), *t))
            .collect())
    }
    async fn guild_removed(&self, _: &str) -> Result<Option<TenantId>, BackendError> {
        Ok(None)
    }
    async fn claimed_by(&self, guild_id: &str) -> Result<Option<TenantId>, BackendError> {
        Ok(self.0.lock().unwrap().get(guild_id).copied())
    }
    async fn pending_departures(&self) -> Result<Vec<String>, BackendError> {
        Ok(Vec::new())
    }
    async fn clear_departures(&self, _: &[String]) -> Result<(), BackendError> {
        Ok(())
    }
}

struct World {
    mock: MockDiscord,
    registry: Arc<FakeRegistry>,
    claims: Arc<FakeClaims>,
    apis: DiscordApis,
}

async fn world(with_shared: bool) -> World {
    let mock = MockDiscord::start().await;
    let registry = Arc::new(FakeRegistry::default());
    let claims = Arc::new(FakeClaims::default());
    let shared = with_shared.then(|| SharedRestBot {
        token: SecretString::new("shared-token"),
        resolver: Arc::new(StaticResolver::new()),
        claims: claims.clone(),
    });
    let apis = DiscordApis::with_proxy(registry.clone(), shared, mock.base.clone());
    World {
        mock,
        registry,
        claims,
        apis,
    }
}

/// inbound-ingress-split「own bot 沒有 gateway 也能送出」: the client is
/// built from the stored token alone and its requests reach Discord.
#[tokio::test]
async fn own_bot_without_gateway_can_send() {
    let w = world(false).await;
    let t = TenantId::random();
    w.registry
        .put(t, "own-token", TenantStatus::Active, BotStatus::Active);
    w.apis.refresh_all().await.unwrap();

    let api = w.apis.api(t).expect("own bot client");
    api.broadcast_typing("123").await.unwrap();
    api.create_reaction("123", "456", "✅").await.unwrap();

    let requests = w.mock.requests();
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/api/v10/channels/123/typing");
    assert!(
        requests
            .iter()
            .all(|r| r.auth.as_deref() == Some("Bot own-token")),
        "{requests:?}"
    );
    assert_eq!(requests[1].method, "PUT");
    assert!(
        requests[1]
            .path
            .starts_with("/api/v10/channels/123/messages/456/reactions/"),
        "{requests:?}"
    );
    // An own tenant is never on the shared bot.
    assert!(!w.apis.uses_shared_bot(t));
    assert!(w.apis.own_api(t).await.is_some());
}

/// A bot whose token Discord rejected, or a tenant that is not active,
/// cannot send; an intent problem does not stop REST.
#[tokio::test]
async fn invalid_token_or_inactive_tenant_gets_none() {
    let w = world(true).await;
    let invalid = TenantId::random();
    let suspended = TenantId::random();
    let intent = TenantId::random();
    w.registry
        .put(invalid, "a", TenantStatus::Active, BotStatus::Invalid);
    w.registry
        .put(suspended, "b", TenantStatus::Suspended, BotStatus::Active);
    w.registry
        .put(intent, "c", TenantStatus::Active, BotStatus::IntentMissing);
    w.apis.refresh_all().await.unwrap();

    assert!(w.apis.api(invalid).is_none());
    assert!(w.apis.own_api(invalid).await.is_none());
    assert!(w.apis.api(suspended).is_none());
    // Never the shared bot instead.
    assert!(!w.apis.uses_shared_bot(invalid));
    assert!(!w.apis.uses_shared_bot(suspended));
    assert!(w.apis.api(intent).is_some());
}

#[tokio::test]
async fn invalidate_rereads_the_tenant() {
    let w = world(true).await;
    let t = TenantId::random();
    w.registry
        .put(t, "old", TenantStatus::Active, BotStatus::Active);
    w.apis.refresh_all().await.unwrap();
    assert!(w.apis.api(t).is_some());

    // Token rejected: cached until the event arrives.
    w.registry
        .put(t, "old", TenantStatus::Active, BotStatus::Invalid);
    assert!(w.apis.api(t).is_some());
    w.apis.invalidate(t).await;
    assert!(w.apis.api(t).is_none());

    // Registered again with a new token: the new token is used.
    w.registry
        .put(t, "new", TenantStatus::Active, BotStatus::Active);
    w.apis.invalidate(t).await;
    w.apis.api(t).unwrap().broadcast_typing("9").await.unwrap();
    assert_eq!(
        w.mock.requests().last().unwrap().auth.as_deref(),
        Some("Bot new")
    );

    // A failed read keeps the current client.
    w.registry.broken.store(true, Ordering::SeqCst);
    w.apis.invalidate(t).await;
    assert!(w.apis.api(t).is_some());
    w.registry.broken.store(false, Ordering::SeqCst);

    // Bot removed (tenant deleted or moved to the shared bot).
    w.registry.remove(t);
    w.apis.invalidate(t).await;
    assert!(w.apis.uses_shared_bot(t));
    assert!(w.apis.own_api(t).await.is_none());
}

/// A bot registered after the last refresh is read on first use.
#[tokio::test]
async fn own_api_reads_a_bot_not_cached_yet() {
    let w = world(false).await;
    w.apis.refresh_all().await.unwrap();
    let t = TenantId::random();
    w.registry
        .put(t, "late", TenantStatus::Active, BotStatus::Active);
    assert!(w.apis.api(t).is_none());
    assert!(w.apis.own_api(t).await.is_some());
    assert!(w.apis.api(t).is_some());
}

#[tokio::test]
async fn tenants_without_a_bot_use_the_shared_bot_once_modes_are_known() {
    let w = world(true).await;
    let t = TenantId::random();
    // Before the first listing nothing is handed out.
    assert!(w.apis.api(t).is_none());
    assert!(!w.apis.uses_shared_bot(t));
    w.apis.refresh_all().await.unwrap();
    assert!(w.apis.uses_shared_bot(t));
    assert!(w.apis.api(t).is_some());
    assert!(w.apis.shared_bot_api().is_some());

    // Without a shared bot: nothing.
    let w = world(false).await;
    w.apis.refresh_all().await.unwrap();
    assert!(!w.apis.uses_shared_bot(t));
    assert!(w.apis.api(t).is_none());
    assert!(w.apis.shared_bot_api().is_none());
}

/// The shared bot's client for a tenant is confined to the tenant's
/// guilds: a channel of another guild is refused before any request.
#[tokio::test(flavor = "current_thread")]
async fn shared_tenant_api_is_confined_to_its_guilds() {
    agents_core::testing::ensure_log_capture();
    let _logs =
        tracing::subscriber::set_default(crate::router::tests::log_capture::Capture::default());
    let w = world(true).await;
    w.apis.refresh_all().await.unwrap();
    let t = TenantId::random();
    let api = w.apis.api(t).unwrap();
    // The mock answers the channel lookup with no body: the lookup fails,
    // and nothing is sent.
    assert!(api.send_message("777", "hi").await.is_err());
    assert!(
        w.mock
            .requests()
            .iter()
            .all(|r| !r.path.ends_with("/messages")),
        "{:?}",
        w.mock.requests()
    );
}

#[tokio::test]
async fn leave_if_unclaimed_uses_the_shared_bots_rest() {
    let w = world(true).await;
    w.claims
        .0
        .lock()
        .unwrap()
        .insert("555".into(), TenantId::random());
    assert!(!w.apis.leave_if_unclaimed("555").await, "claimed: stays");
    assert!(w.mock.requests().is_empty());

    assert!(w.apis.leave_if_unclaimed("666").await);
    let requests = w.mock.requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(requests[0].method, "DELETE");
    assert_eq!(requests[0].path, "/api/v10/users/@me/guilds/666");
    assert_eq!(requests[0].auth.as_deref(), Some("Bot shared-token"));

    // Without a shared bot there is nothing to leave with.
    let w = world(false).await;
    assert!(!w.apis.leave_if_unclaimed("666").await);
    assert!(w.mock.requests().is_empty());
}
