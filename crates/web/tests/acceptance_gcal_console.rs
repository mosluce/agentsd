//! Blind tests: google-calendar-connector D7/D8 (console agent form,
//! locale keys) and docs/google-calendar-setup.md.

mod acceptance_mt3_common;

use acceptance_mt3_common::*;
use agents_channel_discord::BotRegistrar;
use agents_core::config::TenantsConfig;
use agents_core::{ResourceLimits, TenantId};
use agents_store::{MasterKey, SecretString};
use agents_web::console::{ConsoleDeps, DiscordOAuth, router};
use axum::http::StatusCode;
use std::sync::Arc;

/// A second console router (same store) with the given connector switches.
fn browser_router(h: &H, gdrive: bool, gcal: bool) -> axum::Router {
    let master = MasterKey::from_bytes(&[3u8; 32]).unwrap();
    let registrar = BotRegistrar::new(h.store.clone(), master.clone())
        .with_api_base("http://127.0.0.1:9".to_owned());
    router(ConsoleDeps {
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
        gdrive_enabled: gdrive,
        gcal_enabled: gcal,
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
    })
}

async fn setup(gdrive: bool, gcal: bool) -> (H, B, TenantId) {
    let h = H::new().await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    b.router = browser_router(&h, gdrive, gcal);
    (h, b, ws)
}

fn connectors(h: &H, ws: TenantId) -> Vec<String> {
    let mut c = h.agent(ws, "writer").unwrap().connectors;
    c.sort();
    c
}

/// connectors-to-console: connectors are no longer on any agent form; the
/// create form and the tools tab ignore a submitted `connectors` field.
#[tokio::test]
async fn agent_forms_offer_no_connectors_and_ignore_submitted_ones() {
    for (gdrive, gcal) in [(true, true), (true, false)] {
        let (h, mut b, ws) = setup(gdrive, gcal).await;
        let page = b.get(&format!("/console/w/{ws}/agents/new")).await;
        assert!(!page.body.contains("name=\"connectors\""));
        let mut f = agent_form("Writer", "writer", MODEL_B);
        f.push(("connectors", "gdrive"));
        f.push(("connectors", "gcal"));
        let r = b
            .post(&format!("/console/w/{ws}/agents"), &page.csrf(), &f)
            .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
        assert!(connectors(&h, ws).is_empty());

        let url = format!("/console/w/{ws}/agents/writer");
        let tools = b.get(&format!("{url}/tools")).await;
        assert!(!tools.body.contains("name=\"connectors\""));
        let r = b
            .post(
                &url,
                &tools.csrf(),
                &[
                    ("section", "tools"),
                    ("network", "none"),
                    ("connectors", "gdrive"),
                    ("connectors", "gcal"),
                ],
            )
            .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
        assert!(connectors(&h, ws).is_empty());
    }
}

#[test]
fn locale_keys_exist_in_all_languages() {
    for lang in ["en", "ja", "zh-Hant"] {
        let p = format!("{}/locales/{lang}/console.ftl", env!("CARGO_MANIFEST_DIR"));
        let t = std::fs::read_to_string(&p).unwrap();
        for key in [
            "agents-tab-google",
            "agents-google-calendar-title",
            "agents-google-calendar-connect",
            "agents-google-calendar-name",
        ] {
            assert!(
                t.lines().any(|l| l.starts_with(&format!("{key} ="))),
                "{lang} lacks {key}"
            );
        }
        assert!(!t.contains("/calendar connect"), "{lang}");
    }
}

#[test]
fn setup_doc_covers_required_terms_and_config_keys_exist() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
    let doc = std::fs::read_to_string(format!("{root}/docs/google-calendar-setup.md")).unwrap();
    for term in [
        "calendar.app.created",
        "calendar-json.googleapis.com",
        "/calendar/callback",
        "calendar = true",
        "calendar_time_zone",
    ] {
        assert!(doc.contains(term), "doc lacks {term}");
    }
    let cfg = std::fs::read_to_string(format!("{root}/crates/core/src/config.rs")).unwrap();
    assert!(cfg.contains("pub calendar: bool"));
    assert!(cfg.contains("pub calendar_time_zone"));
}
