//! [`LineService`]: the LINE side of the platform, wired together.
//!
//! Built before the chat handler (which needs the channels), so the
//! handlers are attached afterwards ([`LineService::attach`]); events that
//! arrive earlier are saved to the inbound queue and wait there, and a
//! dispatch through [`LineService::dispatcher`] made before the attach
//! waits for it.
//!
//! The webhook only saves events (inbound-ingress-split D1, D5); the
//! worker's consumer claims them and hands each to
//! [`LineService::dispatcher`]. The consumer owns claiming, the replay age,
//! lease expiry and pruning of the queue.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_core::TenantId;
use agents_core::channel::{AttachmentAccess, AttachmentRequest, ChannelAdapter};
use agents_core::config::LineSettings;
use agents_core::inbound::{DispatchOutcome, InboundDispatch, InboundEvent};
use agents_store::Store;
use async_trait::async_trait;
use chrono::Utc;
use tokio::sync::{Notify, watch};

use crate::adapter::{LineShared, TenantLineChannel};
use crate::api::{BotInfo, LineApi, LineApiError};
use crate::buffer::{AttachmentBuffer, BUFFER_MAX_PER_KEY, BUFFER_TTL};
use crate::departures::Departures;
use crate::dispatch::{DispatchDeps, Dispatcher, NOTICE_INTERVAL, NoticeLimiter, TenantHandlers};
use crate::replies::PendingReplies;
use crate::resolver::{LineResolver, StoreLineResolver};

pub struct LineServiceDeps {
    pub settings: LineSettings,
    pub api: Arc<dyn LineApi>,
    pub store: Store,
    /// Base URL of the console (`public_url`), for links in notices.
    pub console_url: String,
    /// Where `line-content:` attachments are downloaded from (the data API
    /// base; [`crate::api::DATA_BASE`] in production).
    pub data_base: String,
}

pub struct LineService {
    api: Arc<dyn LineApi>,
    store: Store,
    bot: BotInfo,
    max_groups: u32,
    max_groups_per_tenant: u32,
    history_runs: u32,
    shared: Arc<LineShared>,
    departures: Arc<Departures>,
    access: Arc<LineContentAccess>,
    /// The channel secret, for the webhook route. Never logged.
    channel_secret: Vec<u8>,
    /// Everything the dispatcher needs but the handlers; taken by the first
    /// [`LineService::attach`] call.
    pending: Mutex<Option<PendingDispatcher>>,
    /// Set once by [`LineService::attach`].
    attached: watch::Sender<Option<Arc<Dispatcher>>>,
    dispatch: Arc<LineDispatch>,
}

impl std::fmt::Debug for LineService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LineService").finish_non_exhaustive()
    }
}

/// Resolves once `rx` turns true (or its sender is gone).
async fn stopped(mut rx: watch::Receiver<bool>) {
    let _ = rx.wait_for(|stop| *stop).await;
}

/// The dispatcher's dependencies before the handlers are attached.
struct PendingDispatcher {
    api: Arc<dyn LineApi>,
    store: Store,
    resolver: Arc<dyn LineResolver>,
    buffer: Arc<AttachmentBuffer>,
    replies: Arc<PendingReplies>,
    notices: Arc<NoticeLimiter>,
    departures: Arc<Departures>,
    max_groups: u32,
    max_groups_per_tenant: u32,
    console_url: String,
}

/// What [`LineService::dispatcher`] returns: the [`Dispatcher`] once
/// attached; until then each dispatch waits for the attach (or for the
/// service's `shutdown`).
struct LineDispatch {
    attached: watch::Receiver<Option<Arc<Dispatcher>>>,
    shutdown: watch::Receiver<bool>,
}

impl LineDispatch {
    fn current(&self) -> Option<Arc<Dispatcher>> {
        self.attached.borrow().clone()
    }

    /// The attached dispatcher, waiting for the attach; `Err` with a reason
    /// class when the service stops first.
    async fn wait(&self) -> Result<Arc<Dispatcher>, &'static str> {
        if let Some(d) = self.current() {
            return Ok(d);
        }
        let mut attached = self.attached.clone();
        tokio::select! {
            () = stopped(self.shutdown.clone()) => Err("shutting_down"),
            d = attached.wait_for(Option::is_some) => match d {
                Ok(d) => d.clone().ok_or("not_attached"),
                // The service was dropped without handlers.
                Err(_) => Err("not_attached"),
            },
        }
    }
}

#[async_trait]
impl InboundDispatch for LineDispatch {
    async fn dispatch(&self, event: InboundEvent) -> DispatchOutcome {
        match self.wait().await {
            Ok(d) => d.dispatch(event).await,
            Err(reason) => {
                tracing::warn!(
                    id = %event.id,
                    reason,
                    "LINE handlers not attached; event skipped"
                );
                DispatchOutcome::Skipped(reason)
            }
        }
    }

    async fn sweep(&self) {
        if let Some(d) = self.current() {
            d.sweep().await;
        }
    }
}

impl LineService {
    /// Checks the access token (`bot_info`; an error means LINE stays
    /// disabled), compares the configured webhook URL with
    /// `<console_url>/webhooks/line` (a mismatch is only logged), and starts
    /// the departure loop as a background task that stops with `shutdown`.
    /// Events are handled through [`LineService::dispatcher`] once the
    /// handlers are attached.
    pub async fn start(
        deps: LineServiceDeps,
        shutdown: watch::Receiver<bool>,
    ) -> Result<Arc<Self>, LineApiError> {
        let LineServiceDeps {
            settings,
            api,
            store,
            console_url,
            data_base,
        } = deps;
        let bot = api.bot_info().await?;

        let console_url = console_url.trim_end_matches('/').to_owned();
        let expected = format!("{console_url}{}", crate::WEBHOOK_PATH);
        match api.webhook_endpoint().await {
            Ok(actual) if actual == expected => {}
            Ok(actual) => tracing::warn!(
                configured = %actual,
                expected = %expected,
                "the LINE webhook URL does not match this platform's public URL"
            ),
            Err(e) => tracing::warn!(error = %e, "could not check the LINE webhook URL"),
        }

        let replies = Arc::new(PendingReplies::new(Duration::from_secs(
            settings.reply_window_secs,
        )));
        let departures = Arc::new(Departures::new(store.clone(), api.clone()));
        tokio::spawn(departures.clone().run(stopped(shutdown.clone())));
        let shared = Arc::new(LineShared::new(api.clone(), store.clone(), replies.clone()));
        let pending = PendingDispatcher {
            api: api.clone(),
            store: store.clone(),
            resolver: Arc::new(StoreLineResolver::new(store.clone())),
            buffer: Arc::new(AttachmentBuffer::new(BUFFER_TTL, BUFFER_MAX_PER_KEY)),
            replies,
            notices: Arc::new(NoticeLimiter::new(NOTICE_INTERVAL)),
            departures: departures.clone(),
            max_groups: settings.max_groups,
            max_groups_per_tenant: settings.max_groups_per_tenant,
            console_url,
        };
        let (attached, attached_rx) = watch::channel(None);
        let dispatch = Arc::new(LineDispatch {
            attached: attached_rx,
            shutdown,
        });

        let access = Arc::new(LineContentAccess {
            data_base: data_base.trim_end_matches('/').to_owned(),
            authorization: format!("Bearer {}", settings.access_token()),
        });

        Ok(Arc::new(Self {
            api,
            store,
            bot,
            max_groups: settings.max_groups,
            max_groups_per_tenant: settings.max_groups_per_tenant,
            history_runs: settings.history_runs,
            shared,
            departures,
            access,
            channel_secret: settings.channel_secret().as_bytes().to_vec(),
            pending: Mutex::new(Some(pending)),
            attached,
            dispatch,
        }))
    }

    /// `[line] history_runs`: runs of history the model requests of LINE
    /// conversations carry (`0`: all; line-history-window D3).
    pub fn history_runs(&self) -> u32 {
        self.history_runs
    }

    /// Connects the tenant handlers (once; later calls are ignored).
    /// Dispatches waiting for them proceed from then on.
    pub fn attach(&self, handlers: Arc<dyn TenantHandlers>) {
        let pending = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let Some(p) = pending else {
            tracing::warn!("LINE handlers are already attached; ignoring");
            return;
        };
        let dispatcher = Arc::new(Dispatcher::new(DispatchDeps {
            api: p.api,
            store: p.store,
            resolver: p.resolver,
            handlers,
            buffer: p.buffer,
            replies: p.replies,
            notices: p.notices,
            departures: p.departures,
            max_groups: p.max_groups,
            max_groups_per_tenant: p.max_groups_per_tenant,
            console_url: p.console_url,
            now: Arc::new(Utc::now),
        }));
        self.attached.send_replace(Some(dispatcher));
    }

    /// The worker side of LINE events: where the consumer hands claimed
    /// `line` events. A dispatch before [`LineService::attach`] waits for
    /// it (and is skipped if the service shuts down first).
    pub fn dispatcher(&self) -> Arc<dyn InboundDispatch> {
        self.dispatch.clone()
    }

    /// The webhook route, to merge into the public router. Saved events
    /// wake nobody: the consumer finds them by polling.
    pub fn webhook_router(&self) -> axum::Router {
        self.webhook_router_with_wake(None)
    }

    /// The webhook route; `wake` is notified after new events are saved
    /// (embedded mode: the consumer of the same process).
    pub fn webhook_router_with_wake(&self, wake: Option<Arc<Notify>>) -> axum::Router {
        crate::webhook::ingress_router(self.channel_secret.clone(), &self.store, wake)
    }

    /// `tenant`'s outbound channel.
    pub fn channel(&self, tenant: TenantId) -> Arc<dyn ChannelAdapter> {
        Arc::new(TenantLineChannel::new(tenant, self.shared.clone()))
    }

    /// Download access for `line-content:` attachment URLs.
    pub fn attachment_access(&self) -> Arc<dyn AttachmentAccess> {
        self.access.clone()
    }

    /// The OA (name, basic id, add-friend link) for the console.
    pub fn bot_info(&self) -> &BotInfo {
        &self.bot
    }

    /// `[line] max_groups` and `max_groups_per_tenant`.
    pub fn group_limits(&self) -> (u32, u32) {
        (self.max_groups, self.max_groups_per_tenant)
    }

    /// Asks for a departure pass now (the console released a group, a
    /// tenant was deleted).
    pub fn wake_departures(&self) {
        self.departures.wake();
    }

    /// The store the service was built with (for wiring checks).
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// The API client (for wiring and tests).
    pub fn api(&self) -> Arc<dyn LineApi> {
        self.api.clone()
    }
}

/// Maps `line-content:<message id>` to LINE's content endpoint with the
/// bearer token. `Debug` never prints the token.
struct LineContentAccess {
    data_base: String,
    /// `Bearer <token>`.
    authorization: String,
}

impl std::fmt::Debug for LineContentAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LineContentAccess")
            .field("data_base", &self.data_base)
            .field("authorization", &"<redacted>")
            .finish()
    }
}

impl AttachmentAccess for LineContentAccess {
    fn resolve(&self, url: &str) -> Option<AttachmentRequest> {
        let id = url.strip_prefix(crate::CONTENT_SCHEME)?;
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return None;
        }
        Some(AttachmentRequest {
            url: format!("{}/v2/bot/message/{id}/content", self.data_base),
            headers: vec![("Authorization".to_owned(), self.authorization.clone())],
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;

    use agents_core::channel::{InboundHandler, InboundMessage};
    use agents_core::config::LineConfig;
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    use super::*;
    use crate::testing::{Call, FakeLineApi, FakeState, json as j, sign, webhook_body};

    const SECRET: &str = "channel-secret";
    const TOKEN: &str = "access-token-xyz";

    fn settings() -> LineSettings {
        LineSettings::new(
            SECRET,
            TOKEN,
            &LineConfig {
                enabled: true,
                max_groups: 77,
                max_groups_per_tenant: 7,
                reply_window_secs: 50,
                replay_max_age_secs: 1800,
                event_retention_days: 7,
                history_runs: 10,
            },
        )
    }

    fn deps(api: Arc<FakeLineApi>, store: Store, console_url: &str) -> LineServiceDeps {
        LineServiceDeps {
            settings: settings(),
            api,
            store,
            console_url: console_url.to_owned(),
            data_base: "https://data.example/".to_owned(),
        }
    }

    #[derive(Default)]
    struct Rec(StdMutex<Vec<(TenantId, InboundMessage)>>);

    struct H(TenantId, Arc<Rec>);

    #[async_trait]
    impl InboundHandler for H {
        async fn handle(&self, msg: InboundMessage) {
            self.1.0.lock().unwrap().push((self.0, msg));
        }
    }

    struct Handlers(Arc<Rec>);

    impl TenantHandlers for Handlers {
        fn handler(&self, tenant: TenantId) -> Arc<dyn InboundHandler> {
            Arc::new(H(tenant, self.0.clone()))
        }
    }

    fn signed(body: Vec<u8>) -> Request<Body> {
        Request::post(crate::WEBHOOK_PATH)
            .header(
                crate::webhook::SIGNATURE_HEADER,
                sign(SECRET.as_bytes(), &body),
            )
            .body(Body::from(body))
            .unwrap()
    }

    async fn wait_until(mut f: impl FnMut() -> bool) -> bool {
        for _ in 0..400 {
            if f() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        false
    }

    #[tokio::test]
    async fn invalid_token_fails_start() {
        let api = Arc::new(FakeLineApi::with_state(FakeState {
            bot_info_error: Some(LineApiError::InvalidToken),
            ..FakeState::default()
        }));
        let store = Store::open_in_memory().await.unwrap();
        let (_tx, rx) = watch::channel(false);
        let err = LineService::start(deps(api.clone(), store, "https://agents.example.com"), rx)
            .await
            .unwrap_err();
        assert!(matches!(err, LineApiError::InvalidToken), "{err:?}");
        assert_eq!(api.calls(), vec![Call::BotInfo]);
    }

    #[tokio::test]
    async fn start_exposes_bot_limits_and_tolerates_webhook_mismatch() {
        let api = Arc::new(FakeLineApi::new());
        let store = Store::open_in_memory().await.unwrap();
        let (_tx, rx) = watch::channel(false);
        // The fake's endpoint is agents.example.com: a mismatch only warns.
        let svc = LineService::start(deps(api.clone(), store, "https://other.example.com/"), rx)
            .await
            .unwrap();
        assert_eq!(svc.bot_info().basic_id, "@ohmyagent");
        assert_eq!(svc.group_limits(), (77, 7));
        assert!(api.calls().contains(&Call::WebhookEndpoint));
        assert_eq!(svc.channel(TenantId::random()).kind(), "line");
        assert!(format!("{svc:?}").contains("LineService"));
        svc.wake_departures();
    }

    #[tokio::test]
    async fn attachment_access_maps_only_line_content_ids() {
        let api = Arc::new(FakeLineApi::new());
        let store = Store::open_in_memory().await.unwrap();
        let (_tx, rx) = watch::channel(false);
        let svc = LineService::start(deps(api, store, "https://agents.example.com"), rx)
            .await
            .unwrap();
        let access = svc.attachment_access();
        let req = access.resolve("line-content:12345abc").unwrap();
        assert_eq!(
            req.url,
            "https://data.example/v2/bot/message/12345abc/content"
        );
        assert_eq!(
            req.headers,
            vec![("Authorization".to_owned(), format!("Bearer {TOKEN}"))]
        );
        assert!(!format!("{req:?}").contains(TOKEN));
        for bad in [
            "line-content:",
            "line-content:../x",
            "line-content:1/2",
            "line-content:1?a=b",
            "https://cdn.discordapp.com/x.png",
            "LINE-CONTENT:1",
        ] {
            assert!(access.resolve(bad).is_none(), "{bad}");
        }
    }

    /// Claims the next pending event as the consumer does.
    async fn claim(store: &Store) -> Option<InboundEvent> {
        let c = store
            .inbound_events()
            .claim_next("test", chrono::TimeDelta::seconds(60), Utc::now())
            .await
            .unwrap()?;
        Some(InboundEvent {
            id: c.id,
            kind: c.kind,
            connection: c.connection,
            chat_key: c.chat_key,
            event_ts_ms: c.event_ts_ms,
            received_at: c.received_at,
            payload_v: c.payload_v,
            payload: c.payload,
        })
    }

    async fn claimed_group(store: &Store) -> TenantId {
        let tenant = store
            .operator()
            .create_tenant("Acme", "owner-a")
            .await
            .unwrap()
            .id;
        let code = store
            .tenant(tenant)
            .create_line_code(agents_store::LineCodeKind::Group, "owner-a", Utc::now())
            .await
            .unwrap()
            .code;
        store
            .operator()
            .redeem_group_code(&code, "G1", "g", 10, 10, Utc::now())
            .await
            .unwrap();
        tenant
    }

    #[tokio::test]
    async fn saved_events_wait_for_attach_then_dispatch() {
        let api = Arc::new(FakeLineApi::new());
        let store = Store::open_in_memory().await.unwrap();
        let tenant = claimed_group(&store).await;
        let (_stop_tx, rx) = watch::channel(false);
        let svc = LineService::start(deps(api, store.clone(), "https://agents.example.com"), rx)
            .await
            .unwrap();
        assert_eq!(svc.store().operator().line_group_count().await.unwrap(), 1);
        assert_eq!(svc.api().bot_info().await.unwrap().user_id, "Ubot");
        let wake = Arc::new(Notify::new());
        let router = svc.webhook_router_with_wake(Some(wake.clone()));

        let body = webhook_body(&[j::text(
            "E1",
            j::group_source("G1", "Uu"),
            "m1",
            "r1",
            "@OA hi",
            Some((0, 3)),
        )]);
        let res = router.clone().oneshot(signed(body.clone())).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        tokio::time::timeout(Duration::from_secs(1), wake.notified())
            .await
            .expect("woken");
        // The plain router saves too (a duplicate here: nothing new).
        let res = svc.webhook_router().oneshot(signed(body)).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let event = claim(&store).await.expect("saved");
        assert_eq!(event.id, "line:E1");
        assert!(claim(&store).await.is_none());

        // Dispatching before the attach waits for it.
        let dispatcher = svc.dispatcher();
        let pending = tokio::spawn({
            let dispatcher = dispatcher.clone();
            async move { dispatcher.dispatch(event).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!pending.is_finished());
        dispatcher.sweep().await;

        let rec = Arc::new(Rec::default());
        svc.attach(Arc::new(Handlers(rec.clone())));
        // A second attach is ignored.
        svc.attach(Arc::new(Handlers(Arc::new(Rec::default()))));
        assert_eq!(pending.await.unwrap(), DispatchOutcome::Done);
        assert!(wait_until(|| rec.0.lock().unwrap().len() == 1).await);
        {
            let seen = rec.0.lock().unwrap();
            assert_eq!(seen[0].0, tenant);
            assert_eq!(seen[0].1.text, "hi");
        }
        dispatcher.sweep().await;
    }

    #[tokio::test]
    async fn dispatch_waiting_for_attach_is_skipped_on_shutdown() {
        let api = Arc::new(FakeLineApi::new());
        let store = Store::open_in_memory().await.unwrap();
        claimed_group(&store).await;
        let (stop_tx, rx) = watch::channel(false);
        let svc = LineService::start(deps(api, store.clone(), "https://agents.example.com"), rx)
            .await
            .unwrap();
        let body = webhook_body(&[j::leave("E1", "G1")]);
        let res = svc.webhook_router().oneshot(signed(body)).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let event = claim(&store).await.unwrap();
        let dispatcher = svc.dispatcher();
        let pending = tokio::spawn(async move { dispatcher.dispatch(event).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        stop_tx.send(true).unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(5), pending)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome, DispatchOutcome::Skipped("shutting_down"));
        // Nothing was handled: the group is still claimed.
        assert_eq!(store.operator().line_group_count().await.unwrap(), 1);
    }
}
