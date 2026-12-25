//! Blind acceptance tests (gcal-multi-calendar) for the console's Google
//! tab, written from the spec: managing calendars, connecting without a
//! name, disconnecting while keeping the calendar list, and the security
//! log entry for removing a calendar.

use std::time::Duration as StdDuration;

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentKey, TenantId};
use agents_store::{SecurityEventFilter, SecurityEventKind};

use super::super::CalendarEntry;
use super::google_tab::FakeGoogle;
use super::*;

const CAL_A: &str = "a@group.calendar.google.com";
const SEG_A: &str = "a%40group.calendar.google.com";
const CAL_B: &str = "b@group.calendar.google.com";
const SEG_B: &str = "b%40group.calendar.google.com";

fn en() -> Tr {
    Tr::new(Lang::En)
}

fn tab(ws: TenantId, slug: &str) -> String {
    format!("/console/w/{ws}/agents/{slug}/google")
}

fn fake(h: &Harness) -> &FakeGoogle {
    h.google.as_deref().expect("platform offers Google")
}

fn key(h: &Harness, ws: TenantId, slug: &str) -> AgentKey {
    h.agent(ws, slug).unwrap().key
}

async fn seed(h: &Harness, ws: TenantId, slug: &str, connectors: &[&str], disabled: bool) {
    h.directory
        .create(
            ws,
            agents_store::AgentDefinition {
                slug: agents_core::AgentId::new(slug).unwrap(),
                name: format!("Agent {slug}"),
                model: "claude-sonnet-5-5".into(),
                effort: Effort::High,
                network: NetworkMode::None,
                instructions: "Keep it short.".into(),
                connectors: connectors.iter().map(|c| (*c).to_owned()).collect(),
                resources: None,
                disabled,
            },
        )
        .await
        .unwrap();
}

fn entry(id: &str, name: &str, is_default: bool) -> CalendarEntry {
    CalendarEntry {
        calendar_id: id.into(),
        name: name.into(),
        is_default,
    }
}

/// Records 行程 (default) and 專案 X for `k`.
fn two_calendars(h: &Harness, k: AgentKey, connected: bool) {
    let mut s = fake(h).state.lock().unwrap();
    if connected {
        s.calendar_connected.insert(k, true);
    }
    s.calendars.insert(
        k,
        vec![entry(CAL_A, "行程", true), entry(CAL_B, "專案 X", false)],
    );
}

fn cals(h: &Harness, k: AgentKey) -> Vec<CalendarEntry> {
    fake(h)
        .state
        .lock()
        .unwrap()
        .calendars
        .get(&k)
        .cloned()
        .unwrap_or_default()
}

async fn setup() -> (Harness, Browser, TenantId) {
    let h = Harness::build_with(
        None,
        true,
        true,
        agents_core::config::RateLimitsConfig {
            console_write_burst: 100,
            ..Default::default()
        },
        true,
    )
    .await;
    let ws = h.workspace("Acme", OWNER).await;
    seed(&h, ws, "a", &[], false).await;
    let b = h.signed_in(OWNER, "Mei").await;
    (h, b, ws)
}

// ---- 在 console 管理日曆 ----------------------------------------------------

#[tokio::test]
async fn lists_calendars_and_marks_the_default() {
    let (h, mut b, ws) = setup().await;
    two_calendars(&h, key(&h, ws, "a"), true);
    let page = b.get(&tab(ws, "a")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("行程") && page.body.contains("專案 X"));
    let badge = en().t("agents-google-calendar-default");
    assert_eq!(page.body.matches(&badge).count(), 1, "one default badge");
    assert!(!page.body.contains(&format!("/calendar/{SEG_A}/default")));
    assert!(page.body.contains(&format!("/calendar/{SEG_B}/default")));
    assert!(page.body.find(&badge).unwrap() < page.body.find("專案 X").unwrap());
}

#[tokio::test]
async fn set_default_moves_the_default() {
    let (h, mut b, ws) = setup().await;
    let k = key(&h, ws, "a");
    two_calendars(&h, k, true);
    let csrf = b.get(&tab(ws, "a")).await.csrf();
    let r = b
        .post(
            &format!("{}/calendar/{SEG_B}/default", tab(ws, "a")),
            &csrf,
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let c = cals(&h, k);
    assert!(!c[0].is_default && c[1].is_default);
}

#[tokio::test]
async fn remove_only_drops_the_record_and_explains_google() {
    let (h, mut b, ws) = setup().await;
    let k = key(&h, ws, "a");
    two_calendars(&h, k, true);
    let page = b.get(&tab(ws, "a")).await;
    assert!(
        page.body.contains("stay in Google Calendar"),
        "{}",
        page.body
    );
    let r = b
        .post(
            &format!("{}/calendar/{SEG_B}/remove", tab(ws, "a")),
            &page.csrf(),
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let c = cals(&h, k);
    assert_eq!(c.len(), 1);
    assert_eq!(c[0].calendar_id, CAL_A);
    let back = b.get(r.location()).await;
    assert!(!back.body.contains("專案 X"));
    assert!(has(
        &back.body,
        &en().t("agents-google-flash-calendar-removed")
    ));
    let calls = fake(&h).calls();
    assert!(
        calls.iter().all(|c| c.starts_with("calendar_remove")),
        "{calls:?}"
    );
}

#[tokio::test]
async fn rename_when_connected_and_invalid_names() {
    let (h, mut b, ws) = setup().await;
    let k = key(&h, ws, "a");
    two_calendars(&h, k, true);
    let page = b.get(&tab(ws, "a")).await;
    assert!(page.body.contains("/rename"));
    let url = format!("{}/calendar/{SEG_A}/rename", tab(ws, "a"));

    let r = b
        .post(&url, &page.csrf(), &[("name", "  行銷行事曆  ")])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(cals(&h, k)[0].name, "行銷行事曆");
    let back = b.get(r.location()).await;
    assert!(back.body.contains("行銷行事曆"));
    assert!(back.body.contains("is now called"), "saved message");

    let long = "長".repeat(201);
    for bad in ["   ", " 專案 X ", long.as_str(), "a\u{7}b"] {
        let csrf = b.get(&tab(ws, "a")).await.csrf();
        let r = b.post(&url, &csrf, &[("name", bad)]).await;
        assert!(r.status.is_client_error(), "{bad:?}: {}", r.status);
        assert_ne!(r.status, StatusCode::NOT_FOUND, "{bad:?}");
        assert!(
            r.body.contains("Enter a calendar name of 1 to")
                || r.body.contains("already has this name"),
            "{bad:?}: error shown"
        );
        assert_eq!(cals(&h, k)[0].name, "行銷行事曆", "{bad:?}");
    }
}

#[tokio::test]
async fn disconnected_agent_lists_calendars_without_rename() {
    let (h, mut b, ws) = setup().await;
    let k = key(&h, ws, "a");
    two_calendars(&h, k, false);
    let page = b.get(&tab(ws, "a")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("行程") && page.body.contains("專案 X"));
    assert!(
        !page.body.contains("/rename"),
        "no rename when disconnected"
    );
    assert!(page.body.contains(&format!("/calendar/{SEG_B}/default")));
    assert!(page.body.contains(&format!("/calendar/{SEG_A}/remove")));
    assert!(page.body.contains(&format!("/calendar/{SEG_B}/remove")));
    let r = b
        .post(
            &format!("{}/calendar/{SEG_B}/default", tab(ws, "a")),
            &page.csrf(),
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let r = b
        .post(
            &format!("{}/calendar/{SEG_A}/remove", tab(ws, "a")),
            &page.csrf(),
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let c = cals(&h, k);
    assert_eq!(c.len(), 1);
    assert!(c[0].is_default && c[0].calendar_id == CAL_B);
}

#[tokio::test]
async fn other_tenants_agent_and_foreign_calendar_ids_are_404() {
    let (h, mut b, ws) = setup().await;
    let k = key(&h, ws, "a");
    two_calendars(&h, k, true);
    let other_ws = h.workspace("Rival", OTHER).await;
    seed(&h, other_ws, "theirs", &["gcal"], false).await;
    let theirs = key(&h, other_ws, "theirs");
    {
        let mut s = fake(&h).state.lock().unwrap();
        s.calendar_connected.insert(theirs, true);
        s.calendars.insert(
            theirs,
            vec![entry("t@group.calendar.google.com", "Theirs", true)],
        );
    }
    let csrf = b.get(&tab(ws, "a")).await.csrf();

    for base in [tab(ws, "theirs"), tab(other_ws, "theirs")] {
        for action in ["rename", "default", "remove"] {
            let r = b
                .post(
                    &format!("{base}/calendar/t%40group.calendar.google.com/{action}"),
                    &csrf,
                    &[("name", "Hijack")],
                )
                .await;
            assert_eq!(r.status, StatusCode::NOT_FOUND, "{base} {action}");
        }
    }
    for id in ["t%40group.calendar.google.com", "nope%40example.com"] {
        for action in ["rename", "default", "remove"] {
            let r = b
                .post(
                    &format!("{}/calendar/{id}/{action}", tab(ws, "a")),
                    &csrf,
                    &[("name", "Hijack")],
                )
                .await;
            assert_eq!(r.status, StatusCode::NOT_FOUND, "{id} {action}");
        }
    }
    assert_eq!(cals(&h, theirs).len(), 1);
    assert_eq!(cals(&h, theirs)[0].name, "Theirs");
    assert_eq!(cals(&h, k).len(), 2);
    assert_eq!(cals(&h, k)[0].name, "行程");
    assert!(cals(&h, k)[0].is_default);
}

#[tokio::test]
async fn calendar_actions_require_csrf() {
    let (h, mut b, ws) = setup().await;
    let k = key(&h, ws, "a");
    two_calendars(&h, k, true);
    for action in [
        format!("calendar/{SEG_B}/rename"),
        format!("calendar/{SEG_B}/default"),
        format!("calendar/{SEG_B}/remove"),
        "calendar/connect".to_owned(),
        "calendar/disconnect".to_owned(),
    ] {
        let r = b
            .post_raw(
                &format!("{}/{action}", tab(ws, "a")),
                &[("name", "Changed")],
                Some(ORIGIN),
            )
            .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{action}");
        let r = b
            .post_raw(
                &format!("{}/{action}", tab(ws, "a")),
                &[("csrf", "forged"), ("name", "Changed")],
                Some(ORIGIN),
            )
            .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{action} forged");
    }
    let c = cals(&h, k);
    assert_eq!(c.len(), 2);
    assert_eq!(c[1].name, "專案 X");
    assert!(c[0].is_default);
    assert!(h.agent(ws, "a").unwrap().connectors.is_empty());
}

// ---- 從 console 發起 Calendar 授權 -------------------------------------------

#[tokio::test]
async fn connect_has_no_name_field_and_records_no_calendar() {
    let (h, mut b, ws) = setup().await;
    let page = b.get(&tab(ws, "a")).await;
    assert!(!page.body.contains("name=\"name\""), "no name field");
    let r = b
        .post(
            &format!("{}/calendar/connect", tab(ws, "a")),
            &page.csrf(),
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(!r.location().starts_with("/console/"), "{}", r.location());
    assert!(
        h.agent(ws, "a")
            .unwrap()
            .connectors
            .iter()
            .any(|c| c == "gcal")
    );
    assert!(cals(&h, key(&h, ws, "a")).is_empty());
}

#[tokio::test]
async fn disabled_agent_stays_disabled_after_connect() {
    let (h, mut b, ws) = setup().await;
    seed(&h, ws, "off", &[], true).await;
    let csrf = b.get(&tab(ws, "off")).await.csrf();
    let r = b
        .post(&format!("{}/calendar/connect", tab(ws, "off")), &csrf, &[])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let a = h.agent(ws, "off").unwrap();
    assert!(a.connectors.iter().any(|c| c == "gcal"));
    assert!(a.disabled);
}

#[tokio::test]
async fn connect_for_other_tenants_agent_is_404() {
    let (h, mut b, ws) = setup().await;
    let other_ws = h.workspace("Rival", OTHER).await;
    seed(&h, other_ws, "theirs", &[], false).await;
    let csrf = b.get(&tab(ws, "a")).await.csrf();
    for base in [tab(ws, "theirs"), tab(other_ws, "theirs")] {
        let r = b
            .post(&format!("{base}/calendar/connect"), &csrf, &[])
            .await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{base}");
    }
    assert!(h.agent(other_ws, "theirs").unwrap().connectors.is_empty());
}

#[tokio::test]
async fn connect_results_are_shown_on_return() {
    let (h, mut b, ws) = setup().await;
    let r = b
        .get(&format!("{}?google=calendar-cancelled", tab(ws, "a")))
        .await;
    assert!(has(
        &r.body,
        &en().t("agents-google-result-calendar-cancelled")
    ));
    two_calendars(&h, key(&h, ws, "a"), true);
    let r = b
        .get(&format!("{}?google=calendar-connected", tab(ws, "a")))
        .await;
    assert!(has(
        &r.body,
        &en().t("agents-google-result-calendar-connected")
    ));
}

// ---- 撤銷 Calendar 授權 -------------------------------------------------------

#[tokio::test]
async fn disconnect_keeps_calendar_list_and_drive() {
    let (h, mut b, ws) = setup().await;
    seed(&h, ws, "both", &["gcal", "gdrive"], false).await;
    let k = key(&h, ws, "both");
    two_calendars(&h, k, true);
    fake(&h)
        .state
        .lock()
        .unwrap()
        .drive_connected
        .insert(k, true);
    let csrf = b.get(&tab(ws, "both")).await.csrf();
    let r = b
        .post(
            &format!("{}/calendar/disconnect", tab(ws, "both")),
            &csrf,
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(r.location().starts_with(&tab(ws, "both")));
    let a = h.agent(ws, "both").unwrap();
    assert!(!a.connectors.iter().any(|c| c == "gcal"));
    assert!(
        a.connectors.iter().any(|c| c == "gdrive"),
        "Drive unaffected"
    );
    {
        let s = fake(&h).state.lock().unwrap();
        assert!(!s.calendar_connected.get(&k).copied().unwrap_or(false));
        assert_eq!(s.drive_connected.get(&k), Some(&true));
    }
    assert_eq!(cals(&h, k).len(), 2, "records kept");
    let back = b.get(r.location()).await;
    assert!(back.body.contains("行程") && back.body.contains("專案 X"));
    assert!(back.body.contains("stays in your Google Calendar"));
}

// ---- security log ------------------------------------------------------------

#[tokio::test]
async fn removing_a_calendar_is_security_logged() {
    let (h, mut b, ws) = setup().await;
    let k = key(&h, ws, "a");
    two_calendars(&h, k, true);
    let csrf = b.get(&tab(ws, "a")).await.csrf();

    let r = b
        .post(
            &format!("{}/calendar/nope%40example.com/remove", tab(ws, "a")),
            &csrf,
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    let r = b
        .post(
            &format!("{}/calendar/{SEG_B}/remove", tab(ws, "a")),
            &csrf,
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);

    let query = || async {
        h.store
            .security_events()
            .query(&SecurityEventFilter {
                kind: Some(SecurityEventKind::GoogleCalendarRemoved),
                limit: Some(100),
                ..SecurityEventFilter::default()
            })
            .await
            .unwrap()
    };
    for _ in 0..200 {
        if !query().await.is_empty() {
            break;
        }
        tokio::time::sleep(StdDuration::from_millis(20)).await;
    }
    tokio::time::sleep(StdDuration::from_millis(100)).await;
    let found = query().await;
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(found[0].tenant, Some(ws));
    assert_eq!(found[0].actor_user_id.as_deref(), Some(OWNER));
}
