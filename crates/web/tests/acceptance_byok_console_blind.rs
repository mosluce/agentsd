//! Blind acceptance tests for the console parts of tenant BYOK
//! (tenant-byok-providers): model API key registration / replacement /
//! removal on the settings page, the per-workspace model select on the
//! agent form, the "model unavailable" flag and the usage page split by
//! credential source.
//!
//! Derived from specs/web-console (管理 Agent, 管理租戶設定, 查看用量),
//! specs/tenant-model-credentials (登記, 加密保存且不再顯示, 更換與移除),
//! specs/usage-metering (用量查詢, 每租戶月度額度) and docs/console.md.
//!
//! Only fake keys are used (`sk-…-FAKE-…`); a recording fake validator
//! stands in for the provider check.

mod acceptance_mt3_common;

use std::sync::{Arc, Mutex};

use acceptance_mt3_common::*;
use agents_channel_discord::BotRegistrar;
use agents_core::config::TenantsConfig;
use agents_core::{ResourceLimits, TenantId};
use agents_store::{
    CredentialSource, KeyProvider, KeyStatus, MasterKey, SecretString, UsageMeta, UsageRecord,
};
use agents_web::console::{
    Clock, ConsoleDeps, DiscordOAuth, KeyValidation, Lang, ModelFamily, ModelKeyValidator,
    ModelOption, ModelPrice, Tr, router,
};
use axum::Router;
use axum::http::{StatusCode, header};

// ----- fixtures ----------------------------------------------------------------

const OPUS: &str = "claude-opus-5-5";
const SONNET: &str = "claude-sonnet-5-5";
/// A Claude model the platform serves but has no price for.
const UNPRICED_CLAUDE: &str = "claude-haiku-5-1";
/// OpenAI models: the platform has no OpenAI provider.
const GPT: &str = "gpt-6.1-sol";
const GPT_MINI: &str = "gpt-6.1-mini";

const OPENAI_KEY_1: &str = "sk-proj-FAKE-0123456789abcdefK1a1";
const OPENAI_KEY_2: &str = "sk-proj-FAKE-fedcba9876543210K2b2";
const ANTHROPIC_KEY: &str = "sk-ant-FAKE-0123456789abcdefA9z9";
const BAD_KEY: &str = "sk-proj-FAKE-BAD-0123456789abcdefX0x0";
const DOWN_KEY: &str = "sk-proj-FAKE-DOWN-0123456789abcdeY0y0";

/// Pieces of the fake keys that must never be visible anywhere.
const SECRET_PARTS: &[&str] = &[
    OPENAI_KEY_1,
    OPENAI_KEY_2,
    ANTHROPIC_KEY,
    BAD_KEY,
    DOWN_KEY,
    "0123456789abcdef",
    "fedcba9876543210",
];

/// Records every check; keys containing `BAD` are rejected, `DOWN` cannot
/// be checked, everything else is valid.
#[derive(Default)]
struct RecValidator {
    calls: Mutex<Vec<(KeyProvider, String)>>,
}

impl RecValidator {
    fn calls(&self) -> Vec<(KeyProvider, String)> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl ModelKeyValidator for RecValidator {
    async fn validate(&self, provider: KeyProvider, key: &str) -> KeyValidation {
        self.calls.lock().unwrap().push((provider, key.to_owned()));
        if key.contains("BAD") {
            KeyValidation::Invalid("the provider rejected the key (HTTP 401)".into())
        } else if key.contains("DOWN") {
            KeyValidation::Unavailable("the provider answered HTTP 503".into())
        } else {
            KeyValidation::Valid
        }
    }
}

fn price(i: u64, o: u64) -> Option<ModelPrice> {
    Some(ModelPrice {
        input_per_mtok_micros: i,
        output_per_mtok_micros: o,
    })
}

fn catalog() -> Vec<ModelOption> {
    vec![
        ModelOption {
            id: OPUS.into(),
            family: ModelFamily::Claude,
            platform_price: price(15_000_000, 75_000_000),
        },
        ModelOption {
            id: SONNET.into(),
            family: ModelFamily::Claude,
            platform_price: price(3_000_000, 15_000_000),
        },
        ModelOption {
            id: UNPRICED_CLAUDE.into(),
            family: ModelFamily::Claude,
            platform_price: None,
        },
        ModelOption {
            id: GPT.into(),
            family: ModelFamily::OpenAi,
            platform_price: None,
        },
        ModelOption {
            id: GPT_MINI.into(),
            family: ModelFamily::OpenAi,
            platform_price: None,
        },
    ]
}

/// The shared harness (store, directory, mock Discord for sign-in) plus a
/// second console router over the same store with this file's model
/// catalog and the recording validator. Sessions live in the store, so a
/// browser signed in through the harness works against this router.
struct T {
    h: H,
    router: Router,
    validator: Arc<RecValidator>,
    master: MasterKey,
}

impl T {
    async fn new() -> Self {
        let h = H::new().await;
        let validator = Arc::new(RecValidator::default());
        let master = MasterKey::from_bytes(&[3u8; 32]).unwrap();
        let registrar = BotRegistrar::new(h.store.clone(), master.clone())
            .with_api_base("http://127.0.0.1:9".to_owned());
        let deps = ConsoleDeps {
            store: h.store.clone(),
            public_url: ORIGIN.parse().unwrap(),
            oauth: DiscordOAuth::new("acc-client-id", SecretString::new(CLIENT_SECRET)),
            line_login: None,
            support_url: None,
            tenants: TenantsConfig {
                max_resources: ResourceLimits {
                    cpus: 2.0,
                    memory_mb: 2048,
                    pids: 512,
                },
                ..TenantsConfig::default()
            },
            models: catalog(),
            platform: agents_core::PlatformModel {
                model: SONNET.into(),
                effort: agents_core::agent::Effort::Medium,
            },
            master_key: master.clone(),
            key_validator: validator.clone(),
            gdrive_enabled: false,
            gcal_enabled: false,
            github: None,
            image_platform_key: false,
            google: None,
            line: None,
            directory: h.directory.clone(),
            bot_status: h.bots.clone(),
            registrar: Arc::new(registrar),
            events: h.sink.clone(),
            clock: h.clock.clone(),
            egress: h.egress.clone(),
            scheduler: h.scheduler.clone(),
            rate_limits: agents_core::config::RateLimitsConfig::default(),
            security_log: None,
            testing_sessions: false,
            chat: None,
        };
        Self {
            router: router(deps),
            h,
            validator,
            master,
        }
    }

    async fn login(&self, user: &str, name: &str) -> B {
        self.login_lang(user, name, None).await
    }

    async fn login_lang(&self, user: &str, name: &str, accept: Option<&str>) -> B {
        let mut b = self.h.browser();
        b.accept_language = accept.map(str::to_owned);
        let r = b.sign_in(&self.h, user, name).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "login failed: {}", r.body);
        b.router = self.router.clone();
        b
    }

    async fn key(&self, ws: TenantId, p: KeyProvider) -> Option<agents_store::ModelKeyInfo> {
        self.h.store.tenant(ws).model_key(p).await.unwrap()
    }

    async fn secret(&self, ws: TenantId, p: KeyProvider) -> Option<String> {
        self.h
            .store
            .tenant(ws)
            .model_key_secret(&self.master, p)
            .await
            .unwrap()
            .map(|s| s.key.expose().to_owned())
    }
}

/// Every message id of the English console locale.
fn message_ids() -> Vec<String> {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/locales/en/console.ftl"
    ))
    .unwrap();
    let ids: Vec<String> = text
        .lines()
        .filter(|l| l.chars().next().is_some_and(|c| c.is_ascii_lowercase()))
        .filter_map(|l| l.split_once(" =").map(|(id, _)| id.trim().to_owned()))
        .collect();
    assert!(ids.iter().any(|i| i == "settings-keys-title"), "ids parsed");
    ids
}

fn en() -> Tr {
    Tr::new(Lang::En)
}

fn settings(ws: TenantId) -> String {
    format!("/console/w/{ws}/settings")
}

fn key_url(ws: TenantId, p: &str) -> String {
    format!("/console/w/{ws}/settings/model-keys/{p}")
}

fn remove_url(ws: TenantId, p: &str) -> String {
    format!("/console/w/{ws}/settings/model-keys/{p}/remove")
}

/// Registers `key` for provider slug `p` through the settings page.
async fn register(b: &mut B, ws: TenantId, p: &str, key: &str) -> R {
    b.submit(&settings(ws), &key_url(ws, p), &[("key", key)])
        .await
}

/// Every header value of a response, for leak checks.
fn header_text(r: &R) -> String {
    r.headers
        .iter()
        .map(|(k, v)| format!("{k}: {}", String::from_utf8_lossy(v.as_bytes())))
        .collect::<Vec<_>>()
        .join("\n")
}

fn assert_no_secret(where_: &str, text: &str) {
    for s in SECRET_PARTS {
        assert!(
            !text.contains(s),
            "{where_} contains (part of) a full API key: {s}"
        );
    }
}

fn assert_browser_clean(b: &B) {
    for (i, body) in b.all_bodies().iter().enumerate() {
        assert_no_secret(&format!("response body #{i}"), body);
    }
}

/// Text that the page's `<select name="model">` offers for `model`.
fn option_label(body: &str, model: &str) -> Option<String> {
    let m = format!("<option value=\"{model}\"");
    let s = body.find(&m)?;
    let rest = &body[s..];
    let gt = rest.find('>')? + 1;
    let end = rest[gt..].find("</option>")?;
    Some(rest[gt..gt + end].to_owned())
}

fn optgroup_label_of(body: &str, model: &str) -> Option<String> {
    let m = format!("<option value=\"{model}\"");
    let s = body.find(&m)?;
    let before = &body[..s];
    let g = before.rfind("<optgroup label=\"")? + "<optgroup label=\"".len();
    let e = before[g..].find('"')?;
    Some(before[g..g + e].to_owned())
}

async fn create_agent(b: &mut B, ws: TenantId, slug: &str, model: &str) -> R {
    b.submit(
        &format!("/console/w/{ws}/agents/new"),
        &format!("/console/w/{ws}/agents"),
        &agent_form(slug, slug, model),
    )
    .await
}

// ===========================================================================
// 登記：valid key shown with hint, registrant, status; never the full key
// ===========================================================================

/// Scenarios 登記有效的 OpenAI Key / 查看模型 Key 狀態 / 查看已登記的 Key.
#[tokio::test]
async fn register_valid_openai_key_shows_hint_registrant_status_never_full_key() {
    let t = T::new().await;
    let ws = t.h.ws("Acme", ALICE).await;
    t.h.add_admin(ws, BOB).await;
    let mut alice = t.login(ALICE, "Alice").await;
    let mut bob = t.login(BOB, "Bobby").await;

    // Before: both providers "not registered", nothing about Bobby.
    let before = alice.get(&settings(ws)).await;
    assert_eq!(before.status, StatusCode::OK);
    assert!(shows(&before.body, &en().t("settings-keys-title")));
    assert_eq!(
        before
            .body
            .matches(&esc(&en().t("settings-key-none")))
            .count(),
        2,
        "Anthropic and OpenAI both show 'no key registered'"
    );
    assert!(!before.body.contains("Bobby") && !before.body.contains(BOB));

    let logs = Logs::default();
    let r = {
        let _g = logs.install();
        // Leading/trailing whitespace is trimmed before checking.
        let padded = format!("  {OPENAI_KEY_1}\n");
        register(&mut bob, ws, "openai", &padded).await
    };
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_no_secret("redirect headers", &header_text(&r));
    assert_no_secret("logs", &logs.text());
    assert_eq!(
        t.validator.calls(),
        vec![(KeyProvider::OpenAi, OPENAI_KEY_1.to_owned())],
        "validated once, trimmed, with the OpenAI provider"
    );

    let info = t.key(ws, KeyProvider::OpenAi).await.expect("key stored");
    assert_eq!(info.status, KeyStatus::Valid);
    assert_eq!(info.created_by, BOB);
    assert_eq!(
        t.secret(ws, KeyProvider::OpenAi).await.as_deref(),
        Some(OPENAI_KEY_1)
    );
    assert!(t.key(ws, KeyProvider::Anthropic).await.is_none());

    // The redirect target (with its flash) is clean too.
    let loc = r.location();
    assert!(
        loc.starts_with(&settings(ws)),
        "redirect to settings: {loc}"
    );
    let after_redirect = bob.get(&loc).await;
    assert_eq!(after_redirect.status, StatusCode::OK);

    let page = alice.get(&settings(ws)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        shows(&page.body, &info.hint),
        "hint {} shown on the settings page",
        info.hint
    );
    assert!(page.body.contains("K1a1"), "last four characters shown");
    assert!(
        page.body.contains("Bobby") || page.body.contains(BOB),
        "registrant shown"
    );
    assert!(shows(&page.body, &en().t("settings-key-status-valid")));
    // Anthropic still unregistered.
    assert!(shows(&page.body, &en().t("settings-key-none")));
    // The key input is never prefilled.
    assert!(!page.body.contains("value=\"sk-"));

    assert_browser_clean(&alice);
    assert_browser_clean(&bob);
}

/// Scenario Key 無效: rejected → 422, the previous key is unchanged.
#[tokio::test]
async fn invalid_key_is_rejected_with_422_and_previous_key_kept() {
    let t = T::new().await;
    let ws = t.h.ws("Acme", ALICE).await;
    let mut b = t.login(ALICE, "Alice").await;
    assert_eq!(
        register(&mut b, ws, "openai", OPENAI_KEY_1).await.status,
        StatusCode::SEE_OTHER
    );
    let before = t.key(ws, KeyProvider::OpenAi).await.unwrap();

    let logs = Logs::default();
    let r = {
        let _g = logs.install();
        register(&mut b, ws, "openai", BAD_KEY).await
    };
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        r.body.contains("the provider rejected the key (HTTP 401)"),
        "reason explained"
    );
    assert!(!r.body.contains("value=\"sk-"), "field not refilled");
    assert_no_secret("422 headers", &header_text(&r));
    assert_no_secret("logs", &logs.text());
    let after = t.key(ws, KeyProvider::OpenAi).await.unwrap();
    assert_eq!(after, before, "previous key unchanged");
    assert_eq!(
        t.secret(ws, KeyProvider::OpenAi).await.as_deref(),
        Some(OPENAI_KEY_1)
    );

    // Invalid Anthropic key on a fresh workspace: nothing stored.
    let ws2 = t.h.ws("Second", ALICE).await;
    let r = register(&mut b, ws2, "anthropic", "sk-ant-FAKE-BAD-0123456789abcdef").await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(t.key(ws2, KeyProvider::Anthropic).await.is_none());
    assert_browser_clean(&b);
}

/// Scenario provider 暫時無法連線: error, nothing stored, nothing changed.
#[tokio::test]
async fn validator_unavailable_stores_nothing() {
    let t = T::new().await;
    let ws = t.h.ws("Acme", ALICE).await;
    let mut b = t.login(ALICE, "Alice").await;
    let r = register(&mut b, ws, "openai", DOWN_KEY).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(r.body.contains("the provider answered HTTP 503"));
    assert!(t.key(ws, KeyProvider::OpenAi).await.is_none());

    // With a key registered, an unavailable check keeps it.
    register(&mut b, ws, "openai", OPENAI_KEY_1).await;
    let before = t.key(ws, KeyProvider::OpenAi).await.unwrap();
    let r = register(&mut b, ws, "openai", DOWN_KEY).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(t.key(ws, KeyProvider::OpenAi).await.unwrap(), before);
    assert_no_secret("422 headers", &header_text(&r));
    assert_browser_clean(&b);
}

/// An empty key is refused without asking the provider.
#[tokio::test]
async fn empty_key_is_refused_without_validation() {
    let t = T::new().await;
    let ws = t.h.ws("Acme", ALICE).await;
    let mut b = t.login(ALICE, "Alice").await;
    let r = register(&mut b, ws, "openai", "   ").await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(t.validator.calls().is_empty());
    assert!(t.key(ws, KeyProvider::OpenAi).await.is_none());
}

// ===========================================================================
// 更換與移除
// ===========================================================================

/// Replacing goes through the same validation; removal via the
/// confirmation page.
#[tokio::test]
async fn replace_and_remove_key() {
    let t = T::new().await;
    let ws = t.h.ws("Acme", ALICE).await;
    let mut b = t.login(ALICE, "Alice").await;
    register(&mut b, ws, "openai", OPENAI_KEY_1).await;
    let v1 = t.key(ws, KeyProvider::OpenAi).await.unwrap();
    // A key marked invalid during a run is shown as such ...
    t.h.store
        .tenant(ws)
        .set_model_key_status(
            KeyProvider::OpenAi,
            v1.version,
            KeyStatus::Invalid,
            Some("HTTP 401 from provider"),
        )
        .await
        .unwrap();
    let page = b.get(&settings(ws)).await;
    assert!(shows(&page.body, &en().t("settings-key-status-invalid")));

    // ... and replacing it validates again and resets the status.
    let r = register(&mut b, ws, "openai", OPENAI_KEY_2).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(t.validator.calls().len(), 2);
    assert_eq!(t.validator.calls()[1].1, OPENAI_KEY_2);
    let v2 = t.key(ws, KeyProvider::OpenAi).await.unwrap();
    assert!(v2.version > v1.version);
    assert_eq!(v2.status, KeyStatus::Valid);
    assert_ne!(v2.hint, v1.hint);
    assert_eq!(
        t.secret(ws, KeyProvider::OpenAi).await.as_deref(),
        Some(OPENAI_KEY_2)
    );
    let page = b.get(&settings(ws)).await;
    assert!(shows(&page.body, &v2.hint));
    assert!(!shows(&page.body, &v1.hint));

    // Removal: confirmation page, then POST.
    let confirm = b.get(&remove_url(ws, "openai")).await;
    assert_eq!(confirm.status, StatusCode::OK);
    assert!(shows(&confirm.body, &v2.hint) || confirm.body.contains("K2b2"));
    assert!(
        t.key(ws, KeyProvider::OpenAi).await.is_some(),
        "GET keeps it"
    );
    let r = b
        .post(&remove_url(ws, "openai"), &confirm.csrf(), &[])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(t.key(ws, KeyProvider::OpenAi).await.is_none());
    assert!(t.secret(ws, KeyProvider::OpenAi).await.is_none());
    let page = b.get(&settings(ws)).await;
    assert_eq!(
        page.body
            .matches(&esc(&en().t("settings-key-none")))
            .count(),
        2
    );
    assert_browser_clean(&b);
}

/// Unknown provider slugs are 404 (GET and POST).
#[tokio::test]
async fn unknown_provider_is_404() {
    let t = T::new().await;
    let ws = t.h.ws("Acme", ALICE).await;
    let mut b = t.login(ALICE, "Alice").await;
    let csrf = b.get(&settings(ws)).await.csrf();
    let r = b
        .post(&key_url(ws, "gemini"), &csrf, &[("key", OPENAI_KEY_1)])
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = b.post(&remove_url(ws, "gemini"), &csrf, &[]).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = b.get(&remove_url(ws, "gemini")).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert!(t.validator.calls().is_empty());
}

// ===========================================================================
// CSRF, GET safety, isolation
// ===========================================================================

/// Writes without (or with a wrong) CSRF token are rejected, nothing
/// changes and the provider is not asked.
#[tokio::test]
async fn csrf_missing_or_wrong_is_rejected_without_change() {
    let t = T::new().await;
    let ws = t.h.ws("Acme", ALICE).await;
    let mut b = t.login(ALICE, "Alice").await;
    register(&mut b, ws, "openai", OPENAI_KEY_1).await;
    let before = t.key(ws, KeyProvider::OpenAi).await.unwrap();
    let calls = t.validator.calls().len();

    // Missing token (Origin is correct).
    let r = b
        .post_with(
            &key_url(ws, "openai"),
            &[("key", OPENAI_KEY_2)],
            &[(header::ORIGIN, ORIGIN)],
        )
        .await;
    assert!(r.status.is_client_error(), "missing csrf: {}", r.status);
    let r = b
        .post_with(&remove_url(ws, "openai"), &[], &[(header::ORIGIN, ORIGIN)])
        .await;
    assert!(
        r.status.is_client_error(),
        "missing csrf remove: {}",
        r.status
    );

    // Wrong token.
    let wrong = "0000000000000000000000000000000000000000000";
    let r = b
        .post(&key_url(ws, "openai"), wrong, &[("key", OPENAI_KEY_2)])
        .await;
    assert!(r.status.is_client_error(), "wrong csrf: {}", r.status);
    let r = b
        .post(&key_url(ws, "anthropic"), wrong, &[("key", ANTHROPIC_KEY)])
        .await;
    assert!(r.status.is_client_error());
    let r = b.post(&remove_url(ws, "openai"), wrong, &[]).await;
    assert!(
        r.status.is_client_error(),
        "wrong csrf remove: {}",
        r.status
    );

    // A valid token from a foreign origin.
    let csrf = b.get(&settings(ws)).await.csrf();
    let r = b
        .post_with(
            &remove_url(ws, "openai"),
            &[("csrf", csrf.as_str())],
            &[(header::ORIGIN, "https://evil.example")],
        )
        .await;
    assert!(r.status.is_client_error(), "cross-origin: {}", r.status);

    assert_eq!(t.key(ws, KeyProvider::OpenAi).await.unwrap(), before);
    assert!(t.key(ws, KeyProvider::Anthropic).await.is_none());
    assert_eq!(t.validator.calls().len(), calls, "provider not asked");
    assert_browser_clean(&b);
}

/// GET requests never register, replace or remove a key.
#[tokio::test]
async fn get_requests_never_change_state() {
    let t = T::new().await;
    let ws = t.h.ws("Acme", ALICE).await;
    let mut b = t.login(ALICE, "Alice").await;
    // GET with a key in the query string does not register.
    let q = format!("{}?key={OPENAI_KEY_1}", key_url(ws, "openai"));
    let r = b.get(&q).await;
    assert_ne!(r.status, StatusCode::SEE_OTHER);
    assert!(t.key(ws, KeyProvider::OpenAi).await.is_none());
    assert!(t.validator.calls().is_empty());

    register(&mut b, ws, "anthropic", ANTHROPIC_KEY).await;
    let before = t.key(ws, KeyProvider::Anthropic).await.unwrap();
    let calls = t.validator.calls().len();
    for path in [
        settings(ws),
        key_url(ws, "anthropic"),
        format!(
            "{}?key=sk-ant-FAKE-other-999999999999",
            key_url(ws, "anthropic")
        ),
        remove_url(ws, "anthropic"),
        format!("{}?confirm=1", remove_url(ws, "anthropic")),
    ] {
        b.get(&path).await;
        assert_eq!(
            t.key(ws, KeyProvider::Anthropic).await.as_ref(),
            Some(&before),
            "GET {path} changed the key"
        );
    }
    assert_eq!(t.validator.calls().len(), calls);
    assert_eq!(
        t.secret(ws, KeyProvider::Anthropic).await.as_deref(),
        Some(ANTHROPIC_KEY)
    );
}

/// A member of another workspace gets 404 for every key route and never
/// sees the hints.
#[tokio::test]
async fn other_workspace_member_gets_404_and_sees_no_hints() {
    let t = T::new().await;
    let ws = t.h.ws("Acme", ALICE).await;
    let other = t.h.ws("Rival", CAROL).await;
    let mut alice = t.login(ALICE, "Alice").await;
    let mut carol = t.login(CAROL, "Carol").await;
    register(&mut alice, ws, "openai", OPENAI_KEY_1).await;
    let info = t.key(ws, KeyProvider::OpenAi).await.unwrap();
    let calls = t.validator.calls().len();

    let csrf = carol.get(&settings(other)).await.csrf();
    for r in [
        carol.get(&settings(ws)).await,
        carol.get(&remove_url(ws, "openai")).await,
        carol
            .post(&key_url(ws, "openai"), &csrf, &[("key", OPENAI_KEY_2)])
            .await,
        carol
            .post(&key_url(ws, "anthropic"), &csrf, &[("key", ANTHROPIC_KEY)])
            .await,
        carol.post(&remove_url(ws, "openai"), &csrf, &[]).await,
    ] {
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);
        assert!(!shows(&r.body, &info.hint));
        assert!(!r.body.contains("K1a1"));
    }
    assert_eq!(t.key(ws, KeyProvider::OpenAi).await.unwrap(), info);
    assert!(t.key(ws, KeyProvider::Anthropic).await.is_none());
    assert_eq!(t.validator.calls().len(), calls);

    // Carol's own settings page shows no keys and not Acme's hint.
    let own = carol.get(&settings(other)).await;
    assert_eq!(own.status, StatusCode::OK);
    assert!(!shows(&own.body, &info.hint));
    assert!(!own.body.contains("K1a1"));
    assert!(t.key(other, KeyProvider::OpenAi).await.is_none());

    // Signed-out visitors cannot see or change anything either.
    let mut anon = t.h.browser();
    anon.router = t.router.clone();
    let r = anon.get(&settings(ws)).await;
    assert!(!shows(&r.body, &info.hint));
    assert_ne!(r.status, StatusCode::OK);
}

// ===========================================================================
// 移除仍在使用的 Key
// ===========================================================================

/// Scenario 移除仍在使用的 Key / 移除 OpenAI Key: the confirmation page
/// lists the agents that become unavailable; afterwards the agent list
/// flags them.
#[tokio::test]
async fn removing_key_in_use_lists_affected_agents_then_flags_them() {
    let t = T::new().await;
    let ws = t.h.ws("Acme", ALICE).await;
    let mut b = t.login(ALICE, "Alice").await;
    register(&mut b, ws, "openai", OPENAI_KEY_1).await;
    let r = create_agent(&mut b, ws, "gptwriter", GPT).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let r = create_agent(&mut b, ws, "claudewriter", SONNET).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);

    // No agent flagged while the key works.
    let list = b.get(&format!("/console/w/{ws}/agents")).await;
    assert!(!shows(&list.body, &en().t("agents-status-key-invalid")));

    let confirm = b.get(&remove_url(ws, "openai")).await;
    assert_eq!(confirm.status, StatusCode::OK);
    assert!(shows(
        &confirm.body,
        &en().t("settings-key-remove-affected-title")
    ));
    // The confirmation says they switch to the platform model.
    assert!(shows(
        &confirm.body,
        &en().t("settings-key-remove-consequence-1")
    ));
    assert!(confirm.body.contains("gptwriter"), "affected agent listed");
    assert!(
        !confirm.body.contains("claudewriter"),
        "Claude agent is not affected by removing the OpenAI key"
    );
    assert!(t.key(ws, KeyProvider::OpenAi).await.is_some());

    let r = b
        .post(&remove_url(ws, "openai"), &confirm.csrf(), &[])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(t.key(ws, KeyProvider::OpenAi).await.is_none());

    // platform-fixed-model: nothing is flagged; the GPT agent runs on the
    // platform model and the overview raises no alert.
    let list = b.get(&format!("/console/w/{ws}/agents")).await;
    assert!(!shows(&list.body, &en().t("agents-status-key-invalid")));
    let ov = b.get(&format!("/console/w/{ws}")).await;
    assert!(!shows(
        &ov.body,
        &en().n("alert-key-invalid-title", "count", 1)
    ));

    // The edit page says the saved model applies once a key is registered,
    // and the saved model is kept.
    let edit = format!("/console/w/{ws}/agents/gptwriter");
    let page = b.get(&edit).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(shows(
        &page.body,
        &en().t2(
            "agents-model-stored-pending",
            "model",
            GPT,
            "provider",
            "OpenAI"
        )
    ));
    assert_eq!(t.h.agent(ws, "gptwriter").unwrap().model, GPT);
}

/// Removing a key no agent depends on shows no affected list; one a Claude
/// agent runs with is listed (it switches to the platform credentials).
#[tokio::test]
async fn removing_unused_key_lists_no_agents() {
    let t = T::new().await;
    let ws = t.h.ws("Acme", ALICE).await;
    let mut b = t.login(ALICE, "Alice").await;
    register(&mut b, ws, "anthropic", ANTHROPIC_KEY).await;
    register(&mut b, ws, "openai", OPENAI_KEY_1).await;
    create_agent(&mut b, ws, "sonnetagent", SONNET).await;
    let confirm = b.get(&remove_url(ws, "openai")).await;
    assert_eq!(confirm.status, StatusCode::OK);
    assert!(!shows(
        &confirm.body,
        &en().t("settings-key-remove-affected-title")
    ));
    let confirm = b.get(&remove_url(ws, "anthropic")).await;
    assert!(shows(
        &confirm.body,
        &en().t("settings-key-remove-affected-title")
    ));
    assert!(confirm.body.contains("sonnetagent"));
    let r = b
        .post(&remove_url(ws, "anthropic"), &confirm.csrf(), &[])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let list = b.get(&format!("/console/w/{ws}/agents")).await;
    assert!(!shows(&list.body, &en().t("agents-status-key-invalid")));
}

// ===========================================================================
// 管理 Agent: per-workspace model select
// ===========================================================================

/// Scenario 登記 OpenAI Key 後出現 OpenAI 模型, plus saving an OpenAI model
/// with and without the key.
#[tokio::test]
async fn openai_models_appear_after_key_and_can_be_saved() {
    let t = T::new().await;
    let ws = t.h.ws("Acme", ALICE).await;
    let mut b = t.login(ALICE, "Alice").await;

    let new = b.get(&format!("/console/w/{ws}/agents/new")).await;
    assert_eq!(new.status, StatusCode::OK);
    // No key: the platform model only.
    assert!(option_label(&new.body, SONNET).is_some());
    assert!(option_label(&new.body, OPUS).is_none());
    assert!(
        option_label(&new.body, GPT).is_none(),
        "OpenAI not offered without a workspace key"
    );
    assert!(
        !new.body.contains(&format!(
            "label=\"{}\"",
            en().t("agents-model-family-openai")
        )),
        "no OpenAI group"
    );
    assert!(option_label(&new.body, UNPRICED_CLAUDE).is_none());

    // Saving an OpenAI model without a key → 422.
    let r = create_agent(&mut b, ws, "gptagent", GPT).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(t.h.agent(ws, "gptagent").is_none());

    register(&mut b, ws, "openai", OPENAI_KEY_1).await;
    let new = b.get(&format!("/console/w/{ws}/agents/new")).await;
    for m in [GPT, GPT_MINI] {
        let label = option_label(&new.body, m).expect("OpenAI model offered");
        assert_eq!(
            label,
            esc(&en().t1("agents-model-workspace-key", "model", m)),
            "labelled as workspace key"
        );
        assert_eq!(
            optgroup_label_of(&new.body, m).as_deref(),
            Some(esc(&en().t("agents-model-family-openai")).as_str()),
            "{m} is in the OpenAI group"
        );
    }
    // Only an OpenAI key: the other Claude models stay out, the platform
    // model stays and shows its price, not "workspace key".
    assert!(option_label(&new.body, OPUS).is_none());
    assert_eq!(
        optgroup_label_of(&new.body, SONNET).as_deref(),
        Some(esc(&en().t("agents-model-family-claude")).as_str())
    );
    let sonnet = option_label(&new.body, SONNET).unwrap();
    assert_ne!(
        sonnet,
        esc(&en().t1("agents-model-workspace-key", "model", SONNET))
    );

    let r = create_agent(&mut b, ws, "gptagent", GPT).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(t.h.agent(ws, "gptagent").unwrap().model, GPT);

    // Edit page of the saved agent preselects the OpenAI model.
    let edit = b.get(&format!("/console/w/{ws}/agents/gptagent")).await;
    assert!(
        edit.body
            .contains(&format!("<option value=\"{GPT}\" selected")),
        "saved model selected"
    );
    assert!(!edit.body.contains("id=\"model-error\""));
    // Switching an existing agent to the other OpenAI model also works.
    let p = format!("/console/w/{ws}/agents/gptagent");
    let r = b
        .submit(&p, &p, &agent_form("gptagent", "gptagent", GPT_MINI))
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(t.h.agent(ws, "gptagent").unwrap().model, GPT_MINI);
}

/// Unpriced platform model → 422, but allowed with a workspace key;
/// a model outside the catalog is always 422.
#[tokio::test]
async fn unpriced_platform_model_needs_workspace_key() {
    let t = T::new().await;
    let ws = t.h.ws("Acme", ALICE).await;
    let mut b = t.login(ALICE, "Alice").await;

    let r = create_agent(&mut b, ws, "haiku", UNPRICED_CLAUDE).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(r.body.contains("id=\"model-error\""));
    assert!(t.h.agent(ws, "haiku").is_none());

    register(&mut b, ws, "anthropic", ANTHROPIC_KEY).await;
    let new = b.get(&format!("/console/w/{ws}/agents/new")).await;
    assert_eq!(
        option_label(&new.body, UNPRICED_CLAUDE).as_deref(),
        Some(esc(&en().t1("agents-model-workspace-key", "model", UNPRICED_CLAUDE)).as_str())
    );
    let r = create_agent(&mut b, ws, "haiku", UNPRICED_CLAUDE).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(t.h.agent(ws, "haiku").unwrap().model, UNPRICED_CLAUDE);

    // Outside the catalog: 422 even with keys for both families.
    register(&mut b, ws, "openai", OPENAI_KEY_1).await;
    let r = create_agent(&mut b, ws, "ghost", "gpt-0-nonexistent").await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(t.h.agent(ws, "ghost").is_none());

    // The OpenAI key does not make the unpriced Claude model available in
    // another workspace.
    let ws2 = t.h.ws("Other", ALICE).await;
    let r = create_agent(&mut b, ws2, "haiku", UNPRICED_CLAUDE).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    let r = create_agent(&mut b, ws2, "gpt", GPT).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
}

// ===========================================================================
// 查看用量
// ===========================================================================

fn rec(key: agents_core::AgentKey, provider: &str, model: &str, cost: u64) -> UsageRecord {
    UsageRecord {
        agent_key: key,
        conversation_id: None,
        run_id: agents_core::RunId::new(),
        provider: provider.into(),
        model: model.into(),
        input_tokens: 1_000,
        output_tokens: 500,
        cache_creation_tokens: 0,
        cache_read_tokens: 0,
        cost_micros: cost,
    }
}

/// Scenarios 混用平台與自帶 Key / 租戶 Key 的成本不計入額度: separate tables,
/// quota ratio from platform cost only.
#[tokio::test]
async fn usage_page_splits_sources_and_quota_counts_platform_only() {
    let t = T::new().await;
    let ws = t.h.ws("Acme", ALICE).await;
    let other = t.h.ws("Rival", CAROL).await;
    let mut b = t.login(ALICE, "Alice").await;
    register(&mut b, ws, "openai", OPENAI_KEY_1).await;
    create_agent(&mut b, ws, "plat", SONNET).await;
    create_agent(&mut b, ws, "own", GPT).await;
    let kp = t.h.agent(ws, "plat").unwrap().key;
    let ko = t.h.agent(ws, "own").unwrap().key;
    let ts = t.h.store.tenant(ws);
    // Platform: $10.00. Tenant key: a legacy estimated $300.00 + one more call.
    ts.record_usage_with(
        &rec(kp, "bedrock", SONNET, 10_000_000),
        UsageMeta::default(),
    )
    .await
    .unwrap();
    ts.record_usage_with(
        &rec(ko, "openai", GPT, 300_000_000),
        UsageMeta {
            source: CredentialSource::Tenant,
            priced: true,
        },
    )
    .await
    .unwrap();
    ts.record_usage_with(
        &rec(ko, "openai", GPT, 0),
        UsageMeta {
            source: CredentialSource::Tenant,
            priced: false,
        },
    )
    .await
    .unwrap();
    // Another workspace's usage must not appear.
    let mut c = t.login(CAROL, "Carol").await;
    create_agent(&mut c, other, "rivalagent", SONNET).await;
    let kr = t.h.agent(other, "rivalagent").unwrap().key;
    t.h.store
        .tenant(other)
        .record_usage_with(
            &rec(kr, "bedrock", SONNET, 77_770_000),
            UsageMeta::default(),
        )
        .await
        .unwrap();
    t.h.store
        .operator()
        .set_monthly_quota(ws, Some(50_000_000))
        .await
        .unwrap();
    t.h.clock.set(chrono::Utc::now());

    // The store agrees with the scenario numbers.
    let now = t.h.clock.now();
    assert_eq!(
        ts.month_usage_by_source(now, CredentialSource::Platform)
            .await
            .unwrap()
            .cost_micros,
        10_000_000
    );

    let r = b.get(&format!("/console/w/{ws}/usage")).await;
    assert_eq!(r.status, StatusCode::OK);
    let body = &r.body;
    let pt = body
        .find(&esc(&en().t("usage-platform-title")))
        .expect("platform table");
    let wt = body
        .find(&esc(&en().t("usage-workspace-title")))
        .expect("workspace-key table");
    assert!(shows(body, &en().t("usage-workspace-intro")));
    assert!(body.contains("$10.00"), "platform cost");
    // The workspace-key table has calls and tokens, never a cost, not even
    // a historical estimate (platform-fixed-model D4).
    assert!(!body.contains("$300.00"), "no workspace-key cost");
    let _ = (pt, wt);
    // Quota: $10 of $50 → 20 %, $40.00 remaining (the $300 is ignored).
    assert!(shows(body, &en().n("usage-quota-percent", "percent", 20)));
    assert!(body.contains("$40.00"), "remaining from platform cost only");
    assert!(body.contains("$50.00"), "quota");
    assert!(
        !shows(body, &en().t("alert-quota-exhausted-title")),
        "quota is not exhausted by workspace-key usage"
    );
    for leak in ["rivalagent", "$77.77"] {
        assert!(!body.contains(leak), "{leak} from another workspace");
    }
    // The overview's usage card does not report the quota as used up.
    let ov = b.get(&format!("/console/w/{ws}")).await;
    assert!(!shows(&ov.body, &en().t("alert-quota-exhausted-title")));
}

/// Without workspace-key usage only the platform table is shown.
#[tokio::test]
async fn usage_page_without_workspace_key_usage_shows_platform_only() {
    let t = T::new().await;
    let ws = t.h.ws("Acme", ALICE).await;
    let mut b = t.login(ALICE, "Alice").await;
    create_agent(&mut b, ws, "plat", SONNET).await;
    let kp = t.h.agent(ws, "plat").unwrap().key;
    t.h.store
        .tenant(ws)
        .record_usage_with(&rec(kp, "bedrock", SONNET, 2_500_000), UsageMeta::default())
        .await
        .unwrap();
    t.h.clock.set(chrono::Utc::now());
    let r = b.get(&format!("/console/w/{ws}/usage")).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body.contains("$2.50"));
    assert!(!shows(&r.body, &en().t("usage-workspace-title")));
}

/// Workspace-key usage alone (e.g. $300 estimated on a $50 quota) never
/// exhausts the quota.
#[tokio::test]
async fn workspace_key_usage_alone_does_not_exhaust_quota() {
    let t = T::new().await;
    let ws = t.h.ws("Acme", ALICE).await;
    let mut b = t.login(ALICE, "Alice").await;
    register(&mut b, ws, "openai", OPENAI_KEY_1).await;
    create_agent(&mut b, ws, "own", GPT).await;
    let ko = t.h.agent(ws, "own").unwrap().key;
    t.h.store
        .tenant(ws)
        .record_usage_with(
            &rec(ko, "openai", GPT, 300_000_000),
            UsageMeta {
                source: CredentialSource::Tenant,
                priced: true,
            },
        )
        .await
        .unwrap();
    t.h.store
        .operator()
        .set_monthly_quota(ws, Some(50_000_000))
        .await
        .unwrap();
    t.h.clock.set(chrono::Utc::now());
    let r = b.get(&format!("/console/w/{ws}/usage")).await;
    assert!(shows(&r.body, &en().n("usage-quota-percent", "percent", 0)));
    assert!(!shows(&r.body, &en().t("alert-quota-exhausted-title")));
    let ov = b.get(&format!("/console/w/{ws}")).await;
    assert!(!shows(&ov.body, &en().t("alert-quota-exhausted-title")));
    assert!(!shows(
        &ov.body,
        &en().n("alert-quota-warning-title", "percent", 100)
    ));
}

// ===========================================================================
// i18n: the new sections in all three locales
// ===========================================================================

/// All three locales render the key section, the model select, the
/// removal confirmation and the split usage page without missing messages.
#[tokio::test]
async fn all_locales_render_new_sections_without_missing_messages() {
    let t = T::new().await;
    for (accept, lang, code) in [
        ("en", Lang::En, "en"),
        ("ja", Lang::Ja, "ja"),
        ("zh-TW", Lang::ZhHant, "zh-Hant"),
    ] {
        let tr = Tr::new(lang);
        let ws = t.h.ws(&format!("Acme {code}"), ALICE).await;
        let mut b = t.login_lang(ALICE, "Alice", Some(accept)).await;
        register(&mut b, ws, "openai", OPENAI_KEY_1).await;
        create_agent(&mut b, ws, "gptagent", GPT).await;
        let ka = t.h.agent(ws, "gptagent").expect("agent created").key;
        t.h.store
            .tenant(ws)
            .record_usage_with(
                &rec(ka, "openai", GPT, 1_230_000),
                UsageMeta {
                    source: CredentialSource::Tenant,
                    priced: true,
                },
            )
            .await
            .unwrap();
        t.h.store
            .tenant(ws)
            .record_usage_with(
                &rec(ka, "openai", GPT, 0),
                UsageMeta {
                    source: CredentialSource::Tenant,
                    priced: false,
                },
            )
            .await
            .unwrap();
        t.h.clock.set(chrono::Utc::now());

        let logs = Logs::default();
        let pages = {
            let _g = logs.install();
            let mut pages = Vec::new();
            for p in [
                settings(ws),
                format!("/console/w/{ws}/agents/new"),
                format!("/console/w/{ws}/agents/gptagent"),
                remove_url(ws, "openai"),
                format!("/console/w/{ws}/usage"),
                format!("/console/w/{ws}/agents"),
            ] {
                let r = b.get(&p).await;
                assert_eq!(r.status, StatusCode::OK, "{code} {p}");
                assert!(
                    r.html_lang().eq_ignore_ascii_case(code),
                    "{p} rendered in {} instead of {code}",
                    r.html_lang()
                );
                pages.push((p, r));
            }
            // Error messages of the key form.
            pages.push((
                "invalid key".into(),
                register(&mut b, ws, "anthropic", "sk-ant-FAKE-BAD-0000000000000").await,
            ));
            pages.push((
                "unavailable".into(),
                register(&mut b, ws, "anthropic", "sk-ant-FAKE-DOWN-000000000000").await,
            ));
            pages.push(("empty".into(), register(&mut b, ws, "anthropic", " ").await));
            pages
        };
        assert!(
            !logs.text().contains("missing console translation"),
            "{code}: missing translations: {}",
            logs.text()
                .lines()
                .filter(|l| l.contains("missing console translation"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        for (p, r) in &pages {
            // A missing message renders as its id.
            for id in message_ids() {
                assert!(
                    !r.body.contains(&format!(">{id}<")) && !r.body.contains(&format!("=\"{id}\"")),
                    "{code} {p}: message id {id} shown instead of a translation"
                );
            }
        }
        let s = &pages[0].1.body;
        assert!(shows(s, &tr.t("settings-keys-title")), "{code} keys title");
        assert!(
            shows(s, &tr.t("settings-key-status-valid")),
            "{code} status"
        );
        assert!(shows(s, &tr.t("settings-key-none")), "{code} none");
        let new = &pages[1].1.body;
        assert_eq!(
            option_label(new, GPT),
            Some(esc(&tr.t1("agents-model-workspace-key", "model", GPT))),
            "{code} workspace-key label"
        );
        assert!(new.contains(&esc(&tr.t("agents-model-family-openai"))));
        let rm = &pages[3].1.body;
        assert!(
            shows(rm, &tr.t("settings-key-remove-affected-title")),
            "{code}"
        );
        assert!(rm.contains("gptagent"));
        let u = &pages[4].1.body;
        assert!(shows(u, &tr.t("usage-platform-title")) || shows(u, &tr.t("usage-quota-title")));
        assert!(
            shows(u, &tr.t("usage-workspace-title")),
            "{code} usage split"
        );
        assert!(
            shows(u, &tr.t("usage-workspace-intro")),
            "{code} estimate note"
        );
        let (_, inv) = &pages[6];
        assert_eq!(inv.status, StatusCode::UNPROCESSABLE_ENTITY);
        let (_, un) = &pages[7];
        assert_eq!(un.status, StatusCode::UNPROCESSABLE_ENTITY);
        let (_, em) = &pages[8];
        assert_eq!(em.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            shows(&em.body, &tr.t("settings-key-error-required")),
            "{code}"
        );
        assert_browser_clean(&b);
    }
}
