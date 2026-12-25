//! Multi-tenancy task 6.3: bot token registration against a mock Discord
//! API. Spec: "登記有效的 token", "無效的 token", "bot 已屬於其他租戶", plus
//! Message Content Intent detection (D13). Tokens must never show up in
//! errors, return values or logs.

use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use agents_channel_discord::{BotRegistrar, RegisterError};
use agents_core::TenantId;
use agents_store::{BotStatus, MasterKey, Store};
use axum::Json;
use axum::Router;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use serde_json::{Value, json};

const VALID: &str = "MTExMTExMTExMTExMTExMTEx.GvalId.abcdefghijklmnopqrstuvwxyz0123456789AB";
const NO_INTENT: &str = "MjIyMjIyMjIyMjIyMjIyMjIy.GnOint.abcdefghijklmnopqrstuvwxyz0123456789CD";
const OWNED: &str = "NDQ0NDQ0NDQ0NDQ0NDQ0NDQ0.GowneD.abcdefghijklmnopqrstuvwxyz0123456789EF";
const USER_ACCOUNT: &str = "MzMzMzMzMzMzMzMzMzMzMzMz.GuseR0.abcdefghijklmnopqrstuvwxyz0123456789GH";
const REVOKED: &str = "OTk5OTk5OTk5OTk5OTk5OTk5.GrevOk.abcdefghijklmnopqrstuvwxyz0123456789IJ";

const ALL_TOKENS: [&str; 5] = [VALID, NO_INTENT, OWNED, USER_ACCOUNT, REVOKED];

fn token_of(headers: &HeaderMap) -> String {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bot "))
        .unwrap_or_default()
        .to_owned()
}

async fn users_me(headers: HeaderMap) -> Result<Json<Value>, StatusCode> {
    let body = match token_of(&headers).as_str() {
        VALID => json!({"id": "111", "username": "helper", "bot": true}),
        NO_INTENT => json!({"id": "222", "username": "quiet", "bot": true}),
        OWNED => json!({"id": "444", "username": "taken", "bot": true}),
        USER_ACCOUNT => json!({"id": "333", "username": "human"}),
        _ => return Err(StatusCode::UNAUTHORIZED),
    };
    Ok(Json(body))
}

async fn applications_me(headers: HeaderMap) -> Result<Json<Value>, StatusCode> {
    let body = match token_of(&headers).as_str() {
        // GATEWAY_MESSAGE_CONTENT_LIMITED plus an unrelated flag.
        VALID => json!({"id": "app-111", "flags": (1u64 << 19) | (1 << 23)}),
        NO_INTENT => json!({"id": "app-222", "flags": 1u64 << 23}),
        OWNED => json!({"id": "app-444", "flags": 1u64 << 18}),
        _ => return Err(StatusCode::UNAUTHORIZED),
    };
    Ok(Json(body))
}

async fn mock_discord() -> String {
    let app = Router::new()
        .route("/users/@me", get(users_me))
        .route("/applications/@me", get(applications_me));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

struct Fixture {
    store: Store,
    registrar: BotRegistrar,
    a: TenantId,
    b: TenantId,
}

async fn fixture() -> Fixture {
    let base = mock_discord().await;
    let store = Store::open_in_memory().await.unwrap();
    let a = store.operator().create_tenant("A", "1").await.unwrap().id;
    let b = store.operator().create_tenant("B", "2").await.unwrap().id;
    let key = MasterKey::from_bytes(&[9u8; 32]).unwrap();
    let registrar = BotRegistrar::new(store.clone(), key).with_api_base(base);
    Fixture {
        store,
        registrar,
        a,
        b,
    }
}

fn assert_no_token(text: &str) {
    for token in ALL_TOKENS {
        assert!(!text.contains(token), "token leaked into: {text}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn valid_token_is_stored_masked() {
    let logs = Capture::default();
    agents_core::testing::ensure_log_capture();
    let _guard = tracing::subscriber::set_default(logs.clone());
    let f = fixture().await;

    let bot = f
        .registrar
        .register(f.a, &format!("  {VALID}\n"))
        .await
        .unwrap();
    assert_eq!(bot.info.bot_user_id, "111");
    assert_eq!(bot.info.application_id, "app-111");
    assert_eq!(bot.info.bot_name, "helper");
    assert_eq!(bot.info.status, BotStatus::Active);
    assert!(bot.message_content_intent);
    assert!(bot.info.masked_token.ends_with(&VALID[VALID.len() - 4..]));
    assert_no_token(&format!("{bot:?}"));

    let ts = f.store.tenant(f.a);
    assert_eq!(ts.bot().await.unwrap().unwrap(), bot.info);
    let key = MasterKey::from_bytes(&[9u8; 32]).unwrap();
    assert_eq!(ts.bot_token(&key).await.unwrap().unwrap().expose(), VALID);
    let text = logs.text();
    assert!(text.contains("bot registered"), "logs captured: {text}");
    assert_no_token(&text);
}

#[tokio::test(flavor = "current_thread")]
async fn invalid_token_is_rejected_and_previous_bot_kept() {
    let logs = Capture::default();
    agents_core::testing::ensure_log_capture();
    let _guard = tracing::subscriber::set_default(logs.clone());
    let f = fixture().await;
    f.registrar.register(f.a, VALID).await.unwrap();

    for (token, expected) in [
        (REVOKED, RegisterError::TokenInvalid),
        (USER_ACCOUNT, RegisterError::TokenInvalid),
        ("short", RegisterError::TokenFormat),
        (
            "has inner whitespace but is long enough to pass the length check xx",
            RegisterError::TokenFormat,
        ),
    ] {
        let err = f.registrar.register(f.a, token).await.unwrap_err();
        assert_eq!(err, expected, "{token}");
        assert_no_token(&format!("{err} {err:?}"));
    }
    let info = f.store.tenant(f.a).bot().await.unwrap().unwrap();
    assert_eq!(info.bot_user_id, "111", "previous registration unchanged");

    // Nothing stored for a tenant without a bot.
    let err = f.registrar.register(f.b, REVOKED).await.unwrap_err();
    assert_eq!(err, RegisterError::TokenInvalid);
    assert!(f.store.tenant(f.b).bot().await.unwrap().is_none());
    assert_no_token(&logs.text());
}

#[tokio::test(flavor = "current_thread")]
async fn bot_of_another_tenant_is_refused_without_naming_it() {
    let logs = Capture::default();
    agents_core::testing::ensure_log_capture();
    let _guard = tracing::subscriber::set_default(logs.clone());
    let f = fixture().await;
    f.registrar.register(f.b, OWNED).await.unwrap();

    let err = f.registrar.register(f.a, OWNED).await.unwrap_err();
    assert_eq!(err, RegisterError::AlreadyRegistered);
    let shown = format!("{err} {err:?}");
    assert!(!shown.contains(&f.b.to_string()), "{shown}");
    assert_no_token(&shown);
    assert!(f.store.tenant(f.a).bot().await.unwrap().is_none());
    // The owner can re-register its own bot.
    f.registrar.register(f.b, OWNED).await.unwrap();
    assert_no_token(&logs.text());
}

#[tokio::test(flavor = "current_thread")]
async fn message_content_intent_off_is_detected() {
    let logs = Capture::default();
    agents_core::testing::ensure_log_capture();
    let _guard = tracing::subscriber::set_default(logs.clone());
    let f = fixture().await;

    let bot = f.registrar.register(f.a, NO_INTENT).await.unwrap();
    assert!(!bot.message_content_intent);
    assert_eq!(bot.info.status, BotStatus::IntentMissing);
    assert_eq!(
        f.store.tenant(f.a).bot().await.unwrap().unwrap().status,
        BotStatus::IntentMissing
    );
    // Re-check reads the flags again with the stored token.
    let again = f.registrar.recheck(f.a).await.unwrap();
    assert!(!again.message_content_intent);
    assert_eq!(again.info.status, BotStatus::IntentMissing);
    assert_eq!(
        f.registrar.recheck(f.b).await.unwrap_err(),
        RegisterError::NotRegistered
    );
    assert_no_token(&logs.text());
}

#[tokio::test(flavor = "current_thread")]
async fn unreachable_discord_saves_nothing() {
    let store = Store::open_in_memory().await.unwrap();
    let a = store.operator().create_tenant("A", "1").await.unwrap().id;
    let key = MasterKey::from_bytes(&[9u8; 32]).unwrap();
    // Nothing listens on port 9 (discard) on localhost in the test sandbox.
    let registrar = BotRegistrar::new(store.clone(), key).with_api_base("http://127.0.0.1:9");
    let err = registrar.register(a, VALID).await.unwrap_err();
    assert_eq!(err, RegisterError::DiscordUnavailable);
    assert!(store.tenant(a).bot().await.unwrap().is_none());
}

/// Minimal `tracing` subscriber that records formatted events and span
/// fields.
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
        let mut fields = Fields(String::new());
        attrs.record(&mut fields);
        self.0.lock().unwrap().push_str(&fields.0);
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, values: &tracing::span::Record<'_>) {
        let mut fields = Fields(String::new());
        values.record(&mut fields);
        self.0.lock().unwrap().push_str(&fields.0);
    }
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut fields = Fields(format!("\n{}", event.metadata().level()));
        event.record(&mut fields);
        self.0.lock().unwrap().push_str(&fields.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}
