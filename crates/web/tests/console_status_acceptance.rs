//! Blind acceptance tests (round 1) of inbound-ingress-split task 6.5:
//! the console's bot status comes from `discord_connections` through
//! `StoreBotStatus` (spec console 顯示接收元件回報的連線狀態): a fresh row
//! shows its state, a row without a heartbeat for over a minute shows
//! unknown and never connected.

mod acceptance_mt3_common;

use std::sync::{Arc, Mutex};

use acceptance_mt3_common::*;
use agents_channel_discord::{BotConnectionState, BotRegistrar};
use agents_core::TenantId;
use agents_core::config::TenantsConfig;
use agents_store::{ConnectionGuild, ConnectionStatus, MasterKey, SecretString, own_connection};
use agents_web::console::{
    BotStatusSource, Clock, ConsoleDeps, DiscordOAuth, Lang, STALE_AFTER_SECS, SharedGuildLeaver,
    StoreBotStatus, Tr, router,
};
use async_trait::async_trait;
use axum::http::StatusCode;
use chrono::Duration;

fn en() -> Tr {
    Tr::new(Lang::En)
}

/// A console router (same store, session table and clock as `h`) whose
/// bot status is `status`.
fn router_with(h: &H, status: Arc<StoreBotStatus>) -> axum::Router {
    let master = MasterKey::from_bytes(&[3u8; 32]).unwrap();
    let registrar = BotRegistrar::new(h.store.clone(), master.clone())
        .with_api_base("http://127.0.0.1:9".to_owned());
    router(ConsoleDeps {
        store: h.store.clone(),
        public_url: ORIGIN.parse().unwrap(),
        oauth: DiscordOAuth::new("acc-client-id", SecretString::new(CLIENT_SECRET)),
        line_login: None,
        support_url: None,
        tenants: TenantsConfig::default(),
        models: vec![agents_web::console::ModelOption {
            id: MODEL_B.into(),
            family: agents_web::console::ModelFamily::Claude,
            platform_price: Some(agents_web::console::ModelPrice {
                input_per_mtok_micros: 3000000,
                output_per_mtok_micros: 15000000,
            }),
        }],
        platform: agents_core::PlatformModel {
            model: MODEL_B.into(),
            effort: agents_core::agent::Effort::Medium,
        },
        master_key: master,
        key_validator: Arc::new(FakeKeyValidator),
        gdrive_enabled: false,
        gcal_enabled: false,
        github: None,
        image_platform_key: false,
        google: None,
        line: None,
        directory: h.directory.clone(),
        bot_status: status,
        registrar: Arc::new(registrar),
        events: h.sink.clone(),
        clock: h.clock.clone(),
        egress: h.egress.clone(),
        scheduler: h.scheduler.clone(),
        rate_limits: agents_core::config::RateLimitsConfig {
            console_write_burst: 10_000,
            ..Default::default()
        },
        security_log: None,
        testing_sessions: false,
        chat: None,
    })
}

fn status_of(h: &H, shared: Option<u32>) -> Arc<StoreBotStatus> {
    let clock: Arc<dyn Clock> = h.clock.clone();
    Arc::new(StoreBotStatus::new(h.store.clone(), clock, shared))
}

async fn report(h: &H, connection: &str, status: ConnectionStatus, age_secs: i64) {
    let at = h.clock.now() - Duration::seconds(age_secs);
    h.store
        .discord_connections()
        .upsert(
            connection,
            status,
            &[ConnectionGuild {
                id: "910000000000000001".into(),
                name: "Acme HQ".into(),
            }],
            at,
        )
        .await
        .unwrap();
}

/// Registers a bot for `ws` through the console (harness router).
async fn register_bot(h: &H, b: &mut B, ws: TenantId) {
    let p = format!("/console/w/{ws}/bot");
    let token = bot_token("Qz9k");
    h.fake_bot(&token, "310000000000000042", "acme-bot", true);
    let r = b.submit(&p, &p, &[("token", &token)]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
}

// ----- StoreBotStatus as a BotStatusSource ---------------------------------------

#[tokio::test]
async fn fresh_row_is_known_and_stale_row_is_unknown() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let s = status_of(&h, None);
    report(&h, &own_connection(ws), ConnectionStatus::Connected, 5).await;
    s.refresh().await.unwrap();
    assert!(!s.status_unknown(ws));
    let v = s.status(ws);
    assert_eq!(v.state, BotConnectionState::Connected);
    assert!(
        v.guilds.iter().any(|g| g.id == "910000000000000001"),
        "guilds come from the row: {v:?}"
    );

    // Heartbeat older than a minute.
    h.clock.advance(Duration::seconds(STALE_AFTER_SECS + 60));
    s.refresh().await.unwrap();
    assert!(s.status_unknown(ws), "stale row must be unknown");

    // A new heartbeat makes it known again.
    h.store
        .discord_connections()
        .heartbeat(&[own_connection(ws)], h.clock.now())
        .await
        .unwrap();
    s.refresh().await.unwrap();
    assert!(!s.status_unknown(ws));
    assert_eq!(s.status(ws).state, BotConnectionState::Connected);
}

#[tokio::test]
async fn invalid_state_is_reported() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let s = status_of(&h, None);
    report(&h, &own_connection(ws), ConnectionStatus::Invalid, 1).await;
    s.refresh().await.unwrap();
    assert!(!s.status_unknown(ws));
    assert_eq!(s.status(ws).state, BotConnectionState::Invalid);
}

#[tokio::test]
async fn shared_bot_unknown_when_stale() {
    let h = H::new().await;
    let s = status_of(&h, Some(25));
    report(&h, "shared", ConnectionStatus::Connected, 2).await;
    s.refresh().await.unwrap();
    let sh = s.shared().expect("shared bot configured");
    assert!(!sh.unknown);
    assert_eq!(sh.max_guilds, 25);
    assert_eq!(sh.view.state, BotConnectionState::Connected);

    h.clock.advance(Duration::seconds(120));
    s.refresh().await.unwrap();
    let sh = s.shared().expect("shared bot configured");
    assert!(sh.unknown, "stale shared row must be unknown");

    // No shared bot configured: no shared mode.
    let none = status_of(&h, None);
    none.refresh().await.unwrap();
    assert!(none.shared().is_none());
}

#[derive(Default)]
struct Leaver(Mutex<Vec<String>>);

#[async_trait]
impl SharedGuildLeaver for Leaver {
    async fn leave_if_unclaimed(&self, guild_id: &str) {
        self.0.lock().unwrap().push(guild_id.to_owned());
    }
}

/// 6.5: leaving an unclaimed guild goes through the worker's leaver.
#[tokio::test]
async fn leave_if_unclaimed_goes_to_the_leaver() {
    let h = H::new().await;
    let leaver = Arc::new(Leaver::default());
    let s =
        StoreBotStatus::new(h.store.clone(), h.clock.clone(), Some(25)).with_leaver(leaver.clone());
    s.leave_if_unclaimed("920000000000000001");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while leaver.0.lock().unwrap().is_empty() {
        assert!(std::time::Instant::now() < deadline, "leaver not called");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(
        leaver.0.lock().unwrap().clone(),
        vec!["920000000000000001".to_owned()]
    );
}

/// `run_every` keeps the snapshot fresh without explicit refreshes.
#[tokio::test]
async fn run_every_refreshes_the_snapshot() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let s = status_of(&h, None);
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(s.clone().run_every(
        std::time::Duration::from_millis(30),
        async move {
            let _ = rx.await;
        },
    ));
    report(&h, &own_connection(ws), ConnectionStatus::Connected, 0).await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while s.status(ws).state != BotConnectionState::Connected {
        assert!(std::time::Instant::now() < deadline, "not refreshed");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    tx.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .expect("stops")
        .unwrap();
}

// ----- the bot page ----------------------------------------------------------------

/// Spec 接收元件停止: the ingress stopped reporting two minutes ago; the
/// bot page shows the state as unknown, not connected. A fresh report shows
/// connected.
#[tokio::test]
async fn bot_page_shows_unknown_for_stale_and_connected_for_fresh() {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    register_bot(&h, &mut b, ws).await;

    let s = status_of(&h, None);
    b.router = router_with(&h, s.clone());
    let p = format!("/console/w/{ws}/bot");
    let connected = en().t("bot-status-connected");
    let unknown = en().t("bot-status-unknown");

    // Fresh.
    report(&h, &own_connection(ws), ConnectionStatus::Connected, 3).await;
    s.refresh().await.unwrap();
    let r = b.get(&p).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(
        badge_count(&r.body, &connected) >= 1,
        "fresh: connected badge"
    );
    assert!(!shows(&r.body, &unknown), "fresh: not unknown: {}", r.body);

    // Stale: no heartbeat for two minutes.
    h.clock.advance(Duration::seconds(120));
    s.refresh().await.unwrap();
    let r = b.get(&p).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(shows(&r.body, &unknown), "stale: unknown");
    assert_eq!(
        badge_count(&r.body, &connected),
        0,
        "stale: no connected badge: {}",
        r.body
    );
    assert!(
        !r.body.contains(&format!("status--ok\">{connected}<")),
        "stale: no ok status"
    );
}

/// Counts status badges reading exactly `text` (the troubleshooting tips
/// also mention the word "Connected" in prose).
fn badge_count(body: &str, text: &str) -> usize {
    let esc_text = esc(text);
    body.matches(&format!(">{esc_text}<"))
        .count()
        .max(body.matches(&format!(">{text}<")).count())
}
