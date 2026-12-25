//! Acceptance (multi-tenancy wave 2, track E, task 6.3): bot token
//! registration against a mock Discord API, plus the store-backed
//! supervisor path (`StoreBotRegistry`, `SupervisorEvent::from_tenant_event`).
//!
//! Valid / invalid / already owned by another tenant / Message Content
//! Intent off; errors, results and logs never contain the token; the
//! "already registered" error never reveals which tenant owns the bot.

use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use agents_channel_discord::registration::{
    GATEWAY_MESSAGE_CONTENT, GATEWAY_MESSAGE_CONTENT_LIMITED,
};
use agents_channel_discord::{
    BotConnection, BotConnectionState, BotConnector, BotRegistrar, BotSession, BotSupervisor,
    RegisterError, StoreBotRegistry, SupervisorEvent, SupervisorOptions,
};
use agents_core::TenantId;
use agents_store::{BotStatus, MasterKey, Store, TenantEventKind};
use axum::Json;
use axum::Router;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use serde_json::{Value, json};

// Tokens, each mapped to a distinct behaviour of the mock Discord API.
const GOOD: &str = "R09PRDAwMDAwMDAwMDAwMDAwMDAw.Accept.good000000000000000000000000000000000";
const GOOD_STRICT: &str =
    "U1RSSUNUMDAwMDAwMDAwMDAwMDAw.Accept.strict0000000000000000000000000000000";
const NO_INTENT: &str = "Tk9JTlRFTlQwMDAwMDAwMDAwMDAw.Accept.nointent00000000000000000000000000000";
const SHARED_BOT: &str = "U0hBUkVEMDAwMDAwMDAwMDAwMDAw.Accept.shared000000000000000000000000000000";
const SHARED_BOT_ROTATED: &str =
    "U0hBUkVEMDAwMDAwMDAwMDAwMDAw.Accept.rotated00000000000000000000000000000";
const REVOKED: &str = "UkVWT0tFRDAwMDAwMDAwMDAwMDAw.Accept.revoked00000000000000000000000000000";
const BROKEN: &str = "QlJPS0VOMDAwMDAwMDAwMDAwMDAw.Accept.broken000000000000000000000000000000";
const ALL: [&str; 7] = [
    GOOD,
    GOOD_STRICT,
    NO_INTENT,
    SHARED_BOT,
    SHARED_BOT_ROTATED,
    REVOKED,
    BROKEN,
];

const TENANT_B_NAME: &str = "Secret Owner Workspace";

#[derive(Default)]
struct Seen(Mutex<Vec<(String, String)>>);

fn bearer(h: &HeaderMap) -> String {
    h.get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

fn token_of(h: &HeaderMap) -> String {
    bearer(h)
        .strip_prefix("Bot ")
        .unwrap_or_default()
        .to_owned()
}

async fn mock(seen: Arc<Seen>) -> String {
    let s1 = seen.clone();
    let s2 = seen;
    let app = Router::new()
        .route(
            "/users/@me",
            get(move |h: HeaderMap| {
                let seen = s1.clone();
                async move {
                    seen.0.lock().unwrap().push(("users".into(), bearer(&h)));
                    let body = match token_of(&h).as_str() {
                        GOOD => json!({"id": "7001", "username": "good", "bot": true}),
                        GOOD_STRICT => json!({"id": "7002", "username": "strict", "bot": true}),
                        NO_INTENT => json!({"id": "7003", "username": "noint", "bot": true}),
                        SHARED_BOT | SHARED_BOT_ROTATED => {
                            json!({"id": "7004", "username": "shared", "bot": true})
                        }
                        BROKEN => return Err(StatusCode::INTERNAL_SERVER_ERROR),
                        _ => return Err(StatusCode::UNAUTHORIZED),
                    };
                    Ok::<Json<Value>, StatusCode>(Json(body))
                }
            }),
        )
        .route(
            "/applications/@me",
            get(move |h: HeaderMap| {
                let seen = s2.clone();
                async move {
                    seen.0.lock().unwrap().push(("apps".into(), bearer(&h)));
                    let body = match token_of(&h).as_str() {
                        GOOD => json!({"id": "a7001", "flags": GATEWAY_MESSAGE_CONTENT_LIMITED}),
                        GOOD_STRICT => json!({"id": "a7002", "flags": GATEWAY_MESSAGE_CONTENT}),
                        NO_INTENT => json!({"id": "a7003", "flags": (1u64 << 17) | (1 << 20)}),
                        SHARED_BOT | SHARED_BOT_ROTATED => {
                            json!({"id": "a7004", "flags": GATEWAY_MESSAGE_CONTENT})
                        }
                        _ => return Err(StatusCode::UNAUTHORIZED),
                    };
                    Ok::<Json<Value>, StatusCode>(Json(body))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}/")
}

fn key() -> MasterKey {
    MasterKey::from_bytes(&[42u8; 32]).unwrap()
}

struct Fx {
    store: Store,
    reg: BotRegistrar,
    seen: Arc<Seen>,
    a: TenantId,
    b: TenantId,
}

async fn fx() -> Fx {
    let seen = Arc::new(Seen::default());
    let base = mock(seen.clone()).await;
    let store = Store::open_in_memory().await.unwrap();
    let a = store
        .operator()
        .create_tenant("Tenant A", "1")
        .await
        .unwrap()
        .id;
    let b = store
        .operator()
        .create_tenant(TENANT_B_NAME, "2")
        .await
        .unwrap()
        .id;
    // Trailing slash on purpose: the base URL must be normalised.
    let reg = BotRegistrar::new(store.clone(), key()).with_api_base(base);
    Fx {
        store,
        reg,
        seen,
        a,
        b,
    }
}

fn no_token(text: &str) {
    for t in ALL {
        assert!(!text.contains(t), "token leaked: {text}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn valid_tokens_both_intent_flags_and_bot_auth_header() {
    let logs = Capture::default();
    agents_core::testing::ensure_log_capture();
    let _g = tracing::subscriber::set_default(logs.clone());
    let f = fx().await;

    let limited = f.reg.register(f.a, GOOD).await.unwrap();
    assert!(limited.message_content_intent);
    assert_eq!(limited.info.status, BotStatus::Active);
    assert_eq!(limited.info.bot_user_id, "7001");
    assert_eq!(limited.info.application_id, "a7001");
    no_token(&format!("{limited:?}"));
    assert!(!limited.info.masked_token.is_empty());

    let strict = f.reg.register(f.b, GOOD_STRICT).await.unwrap();
    assert!(strict.message_content_intent);
    assert_eq!(strict.info.status, BotStatus::Active);
    no_token(&format!("{strict:?}"));

    // Discord was called with the `Bot <token>` scheme on both endpoints.
    let seen = f.seen.0.lock().unwrap().clone();
    assert!(seen.contains(&("users".into(), format!("Bot {GOOD}"))));
    assert!(seen.contains(&("apps".into(), format!("Bot {GOOD}"))));

    // Stored encrypted: readable with the master key only.
    let ta = f.store.tenant(f.a);
    assert_eq!(ta.bot_token(&key()).await.unwrap().unwrap().expose(), GOOD);
    let wrong = MasterKey::from_bytes(&[7u8; 32]).unwrap();
    if let Ok(Some(t)) = ta.bot_token(&wrong).await {
        assert_ne!(t.expose(), GOOD, "decrypted with the wrong key");
    }
    no_token(&format!("{:?}", ta.bot().await.unwrap()));
    no_token(&logs.text());
}

#[tokio::test(flavor = "current_thread")]
async fn invalid_and_unavailable_tokens_store_nothing() {
    let logs = Capture::default();
    agents_core::testing::ensure_log_capture();
    let _g = tracing::subscriber::set_default(logs.clone());
    let f = fx().await;

    let err = f.reg.register(f.a, REVOKED).await.unwrap_err();
    assert_eq!(err, RegisterError::TokenInvalid);
    no_token(&format!("{err} {err:?}"));
    let err = f.reg.register(f.a, BROKEN).await.unwrap_err();
    assert_eq!(err, RegisterError::DiscordUnavailable);
    no_token(&format!("{err} {err:?}"));
    assert!(f.store.tenant(f.a).bot().await.unwrap().is_none());

    // With a bot already registered, a bad token leaves it in place.
    f.reg.register(f.a, GOOD).await.unwrap();
    for bad in [REVOKED, BROKEN] {
        assert!(f.reg.register(f.a, bad).await.is_err());
        let ta = f.store.tenant(f.a);
        assert_eq!(ta.bot().await.unwrap().unwrap().bot_user_id, "7001");
        assert_eq!(ta.bot_token(&key()).await.unwrap().unwrap().expose(), GOOD);
    }
    no_token(&logs.text());
}

#[tokio::test(flavor = "current_thread")]
async fn bot_owned_by_another_tenant_is_refused_anonymously() {
    let logs = Capture::default();
    agents_core::testing::ensure_log_capture();
    let _g = tracing::subscriber::set_default(logs.clone());
    let f = fx().await;
    f.reg.register(f.b, SHARED_BOT).await.unwrap();
    f.reg.register(f.a, GOOD).await.unwrap();

    // Same bot user id, even with a rotated token: refused for A.
    for token in [SHARED_BOT, SHARED_BOT_ROTATED] {
        let err = f.reg.register(f.a, token).await.unwrap_err();
        assert_eq!(err, RegisterError::AlreadyRegistered);
        let shown = format!("{err} {err:?} {}", err.message_key());
        assert!(!shown.contains(&f.b.to_string()), "{shown}");
        assert!(!shown.contains(TENANT_B_NAME), "{shown}");
        no_token(&shown);
    }
    // A keeps its own bot, B keeps its token.
    let ta = f.store.tenant(f.a);
    assert_eq!(ta.bot().await.unwrap().unwrap().bot_user_id, "7001");
    let tb = f.store.tenant(f.b);
    assert_eq!(
        tb.bot_token(&key()).await.unwrap().unwrap().expose(),
        SHARED_BOT
    );

    // The owner may rotate its own token.
    f.reg.register(f.b, SHARED_BOT_ROTATED).await.unwrap();
    assert_eq!(
        tb.bot_token(&key()).await.unwrap().unwrap().expose(),
        SHARED_BOT_ROTATED
    );

    // Once B removes its bot, A may register it.
    tb.remove_bot().await.unwrap();
    let got = f.reg.register(f.a, SHARED_BOT).await.unwrap();
    assert_eq!(got.info.bot_user_id, "7004");
    no_token(&logs.text());
}

#[tokio::test(flavor = "current_thread")]
async fn intent_off_is_reported_and_persisted() {
    let logs = Capture::default();
    agents_core::testing::ensure_log_capture();
    let _g = tracing::subscriber::set_default(logs.clone());
    let f = fx().await;
    let got = f.reg.register(f.a, NO_INTENT).await.unwrap();
    assert!(!got.message_content_intent);
    assert_eq!(got.info.status, BotStatus::IntentMissing);
    assert_eq!(
        f.store.tenant(f.a).bot().await.unwrap().unwrap().status,
        BotStatus::IntentMissing
    );
    // Replacing it with a token whose app has the intent clears the state.
    let got = f.reg.register(f.a, GOOD).await.unwrap();
    assert!(got.message_content_intent);
    assert_eq!(
        f.store.tenant(f.a).bot().await.unwrap().unwrap().status,
        BotStatus::Active
    );
    no_token(&logs.text());
}

// ----------------------------------- store-backed supervisor integration

struct Noop;
impl BotConnection for Noop {
    fn shutdown(&self) {}
    fn update_commands(&self, _: Vec<String>, _: Vec<String>) {}
}

#[derive(Default)]
struct Rec(Mutex<Vec<(TenantId, String)>>);
impl BotConnector for Rec {
    fn connect(&self, s: BotSession) -> Box<dyn BotConnection> {
        self.0
            .lock()
            .unwrap()
            .push((s.tenant, s.token.expose().to_owned()));
        Box::new(Noop)
    }
}

#[tokio::test]
async fn registered_bot_reaches_supervisor_via_tenant_events() {
    let f = fx().await;
    let conn = Arc::new(Rec::default());
    let (sup, _task) = BotSupervisor::spawn(
        Arc::new(StoreBotRegistry::new(f.store.clone(), key())),
        conn.clone(),
        SupervisorOptions::default(),
    );
    sup.flush().await;
    assert!(conn.0.lock().unwrap().is_empty());
    assert_eq!(sup.status(f.a).state, BotConnectionState::NotRegistered);

    // Register, then translate the stored tenant event.
    f.reg.register(f.a, GOOD).await.unwrap();
    assert_eq!(
        SupervisorEvent::from_tenant_event(f.a, TenantEventKind::BotChanged),
        Some(SupervisorEvent::BotChanged(f.a))
    );
    assert_eq!(
        SupervisorEvent::from_tenant_event(f.a, TenantEventKind::QuotaChanged),
        None
    );
    sup.notify(SupervisorEvent::from_tenant_event(f.a, TenantEventKind::BotChanged).unwrap());
    sup.flush().await;
    assert_eq!(conn.0.lock().unwrap().clone(), vec![(f.a, GOOD.to_owned())]);

    // Tenant deletion in the store: the supervisor forgets it.
    let deleted = f.store.tenant(f.a).delete_tenant().await.unwrap();
    assert_eq!(deleted.tenant_id, f.a);
    sup.notify(SupervisorEvent::from_tenant_event(f.a, TenantEventKind::Deleted).unwrap());
    sup.flush().await;
    assert_eq!(sup.status(f.a).state, BotConnectionState::NotRegistered);
    // A BotChanged for a deleted tenant does not reconnect it.
    sup.notify(SupervisorEvent::BotChanged(f.a));
    sup.flush().await;
    assert_eq!(conn.0.lock().unwrap().len(), 1);
    assert_eq!(sup.status(f.a).state, BotConnectionState::NotRegistered);
    sup.stop().await;
}

// ------------------------------------------------------- log capture

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<String>>);

impl Capture {
    fn text(&self) -> String {
        self.0.lock().unwrap().clone()
    }
}

struct Fields(String);

impl tracing::field::Visit for Fields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let _ = write!(self.0, " {}={:?}", field.name(), value);
    }
}

impl tracing::Subscriber for Capture {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, attrs: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        let mut f = Fields(String::new());
        attrs.record(&mut f);
        self.0.lock().unwrap().push_str(&f.0);
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, values: &tracing::span::Record<'_>) {
        let mut f = Fields(String::new());
        values.record(&mut f);
        self.0.lock().unwrap().push_str(&f.0);
    }
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut f = Fields(format!("\n{}", event.metadata().level()));
        event.record(&mut f);
        self.0.lock().unwrap().push_str(&f.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}
