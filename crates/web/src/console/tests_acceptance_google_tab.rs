//! Blind acceptance tests (connectors-to-console) for the console's
//! "Google services" agent tab, written from the spec: routes
//! `GET …/agents/{agent}/google` and the POST actions under
//! `…/google/drive/*` and `…/google/calendar/*`, and the `?google=` outcome.

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentKey, TenantId};

use super::super::CalendarEntry;
use super::google_tab::FakeGoogle;
use super::*;

fn en() -> Tr {
    Tr::new(Lang::En)
}

fn tab(ws: TenantId, slug: &str) -> String {
    format!("/console/w/{ws}/agents/{slug}/google")
}

async fn seed(
    h: &Harness,
    ws: TenantId,
    slug: &str,
    name: &str,
    connectors: &[&str],
    disabled: bool,
) {
    h.directory
        .create(
            ws,
            agents_store::AgentDefinition {
                slug: agents_core::AgentId::new(slug).unwrap(),
                name: name.into(),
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

fn fake(h: &Harness) -> &FakeGoogle {
    h.google.as_deref().expect("platform offers Google")
}

fn key(h: &Harness, ws: TenantId, slug: &str) -> AgentKey {
    h.agent(ws, slug).unwrap().key
}

fn file(id: &str, name: &str, created: bool) -> DriveFileView {
    DriveFileView {
        id: id.into(),
        name: name.into(),
        mime_type: "text/plain".into(),
        created_by_agent: created,
        link_shared: false,
        added_at: "2026-11-01T08:00:00Z".parse().unwrap(),
    }
}

/// Marks Drive connected for `slug` with `files`.
fn drive_connected(h: &Harness, k: AgentKey, files: Vec<DriveFileView>) {
    let mut s = fake(h).state.lock().unwrap();
    s.drive_connected.insert(k, true);
    s.files.insert(k, files);
}

/// The id (and its path segment) of the calendar the helpers record.
const CAL_ID: &str = "cal1@group.calendar.google.com";
const CAL_SEG: &str = "cal1%40group.calendar.google.com";
const CAL2_ID: &str = "cal2@group.calendar.google.com";
const CAL2_SEG: &str = "cal2%40group.calendar.google.com";

fn entry(id: &str, name: &str, is_default: bool) -> CalendarEntry {
    CalendarEntry {
        calendar_id: id.into(),
        name: name.into(),
        is_default,
    }
}

/// Marks Calendar connected for `k` with one default calendar `name`.
fn calendar_connected(h: &Harness, k: AgentKey, name: &str) {
    let mut s = fake(h).state.lock().unwrap();
    s.calendar_connected.insert(k, true);
    s.calendars.insert(k, vec![entry(CAL_ID, name, true)]);
}

fn calendars(h: &Harness, k: AgentKey) -> Vec<CalendarEntry> {
    fake(h)
        .state
        .lock()
        .unwrap()
        .calendars
        .get(&k)
        .cloned()
        .unwrap_or_default()
}

fn file_ids(h: &Harness, k: AgentKey) -> Vec<String> {
    fake(h)
        .state
        .lock()
        .unwrap()
        .files
        .get(&k)
        .map(|f| f.iter().map(|f| f.id.clone()).collect())
        .unwrap_or_default()
}

fn cal_name(h: &Harness, k: AgentKey) -> Option<String> {
    calendars(h, k).first().map(|c| c.name.clone())
}

/// Number of links in the agent tab navigation.
fn tab_count(body: &str) -> usize {
    let Some(start) = body.find("class=\"tabs\"") else {
        return 0;
    };
    let rest = &body[start..];
    let end = rest.find("</nav>").unwrap_or(rest.len());
    rest[..end].matches("<a ").count()
}

/// Workspace "Acme" (OWNER) with agent `mkt` 行銷助理, signed in.
async fn setup(drive: bool, calendar: bool) -> (Harness, Browser, TenantId) {
    let h = Harness::with_google(drive, calendar).await;
    let ws = h.workspace("Acme", OWNER).await;
    seed(&h, ws, "mkt", "行銷助理", &[], false).await;
    let b = h.signed_in(OWNER, "Mei").await;
    (h, b, ws)
}

// ---- Agent 頁分頁 ------------------------------------------------------------

#[tokio::test]
async fn six_tabs_with_google_services() {
    let (_h, mut b, ws) = setup(true, true).await;
    let page = b.get(&format!("/console/w/{ws}/agents/mkt")).await;
    assert_eq!(page.status, StatusCode::OK);
    // Six since agent-skills added the "Skills" tab.
    assert_eq!(tab_count(&page.body), 6, "six tabs");
    assert!(has(&page.body, "Google services"));
    assert!(page.body.contains(&tab(ws, "mkt")));
    let g = b.get(&tab(ws, "mkt")).await;
    assert_eq!(g.status, StatusCode::OK);
    assert_eq!(tab_count(&g.body), 6);
    assert!(has(&g.body, "Google Drive"));
    assert!(has(&g.body, "Google Calendar"));

    b.accept_language = Some("zh-TW".into());
    let g = b.get(&tab(ws, "mkt")).await;
    assert!(has(&g.body, "Google 服務"), "zh-Hant tab name");
}

#[tokio::test]
async fn no_google_service_hides_the_tab() {
    let h = Harness::with_google(false, false).await;
    let ws = h.workspace("Acme", OWNER).await;
    seed(&h, ws, "mkt", "行銷助理", &[], false).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let page = b.get(&format!("/console/w/{ws}/agents/mkt")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(tab_count(&page.body), 5, "five tabs");
    assert!(!has(&page.body, "Google services"));
    assert!(!page.body.contains(&tab(ws, "mkt")));
    assert_eq!(b.get(&tab(ws, "mkt")).await.status, StatusCode::NOT_FOUND);
    // Actions are not available either.
    let csrf = page.csrf();
    for action in ["drive/connect", "calendar/connect"] {
        let r = b
            .post(
                &format!("{}/{action}", tab(ws, "mkt")),
                &csrf,
                &[("name", "x")],
            )
            .await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{action}");
    }
}

#[tokio::test]
async fn drive_only_platform_does_not_mention_calendar() {
    let (_h, mut b, ws) = setup(true, false).await;
    let g = b.get(&tab(ws, "mkt")).await;
    assert_eq!(g.status, StatusCode::OK);
    assert!(has(&g.body, "Google Drive"));
    assert!(!g.body.contains("Google Calendar"), "no Calendar mention");
    assert!(!g.body.contains("google/calendar"));
    let r = b
        .post(
            &format!("{}/calendar/connect", tab(ws, "mkt")),
            &g.csrf(),
            &[("name", "x")],
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn other_tenants_agent_is_not_found_for_every_route() {
    let (h, mut b, ws) = setup(true, true).await;
    let other_ws = h.workspace("Rival", OTHER).await;
    seed(&h, other_ws, "theirs", "Theirs", &[], false).await;
    let theirs = key(&h, other_ws, "theirs");
    drive_connected(&h, theirs, vec![file("t1", "T1", false)]);
    calendar_connected(&h, theirs, "Their cal");
    let csrf = b.get(&tab(ws, "mkt")).await.csrf();
    for base in [tab(ws, "theirs"), tab(other_ws, "theirs")] {
        assert_eq!(b.get(&base).await.status, StatusCode::NOT_FOUND, "{base}");
        for action in [
            "drive/connect",
            "drive/pick",
            "drive/remove",
            "drive/disconnect",
            "calendar/connect",
            "calendar/cal1%40group.calendar.google.com/rename",
            "calendar/cal1%40group.calendar.google.com/default",
            "calendar/cal1%40group.calendar.google.com/remove",
            "calendar/disconnect",
        ] {
            let r = b
                .post(
                    &format!("{base}/{action}"),
                    &csrf,
                    &[("file", "t1"), ("name", "Hijack")],
                )
                .await;
            assert_eq!(r.status, StatusCode::NOT_FOUND, "{base}/{action}");
        }
    }
    assert_eq!(file_ids(&h, theirs), ["t1"]);
    assert_eq!(cal_name(&h, theirs).as_deref(), Some("Their cal"));
    let s = fake(&h).state.lock().unwrap();
    assert_eq!(s.drive_connected.get(&theirs), Some(&true));
    assert_eq!(s.calendar_connected.get(&theirs), Some(&true));
    drop(s);
    assert!(h.agent(other_ws, "theirs").unwrap().connectors.is_empty());
}

#[tokio::test]
async fn search_finds_the_google_tab() {
    let (_h, mut b, ws) = setup(true, true).await;
    b.accept_language = Some("zh-TW".into());
    let q: String = url::form_urlencoded::byte_serialize("行銷助理 Google".as_bytes()).collect();
    let r = b.get(&format!("/console/w/{ws}/search.json?q={q}")).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
    let hits = v["hits"].as_array().unwrap();
    let hit = hits
        .iter()
        .find(|h| {
            let l = h["label"].as_str().unwrap_or("");
            l.contains("Google 服務") && l.contains("行銷助理")
        })
        .unwrap_or_else(|| panic!("no Google 服務 hit: {}", r.body));
    assert!(
        hit["href"]
            .as_str()
            .unwrap()
            .ends_with("/agents/mkt/google"),
        "{hit}"
    );
}

#[tokio::test]
async fn search_has_no_google_tab_without_services() {
    let h = Harness::with_google(false, false).await;
    let ws = h.workspace("Acme", OWNER).await;
    seed(&h, ws, "mkt", "行銷助理", &[], false).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let q: String = url::form_urlencoded::byte_serialize("行銷助理 Google".as_bytes()).collect();
    let r = b.get(&format!("/console/w/{ws}/search.json?q={q}")).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(!r.body.contains("/agents/mkt/google"), "{}", r.body);
}

// ---- connect -----------------------------------------------------------------

#[tokio::test]
async fn drive_connect_enables_connector_and_redirects_disabled_stays_disabled() {
    let (h, mut b, ws) = setup(true, true).await;
    seed(&h, ws, "off", "Off agent", &[], true).await;
    let csrf = b.get(&tab(ws, "off")).await.csrf();
    let r = b
        .post(&format!("{}/drive/connect", tab(ws, "off")), &csrf, &[])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(!r.location().is_empty());
    assert!(
        !r.location().starts_with(&tab(ws, "off")),
        "goes to the OAuth link, not back: {}",
        r.location()
    );
    let a = h.agent(ws, "off").unwrap();
    assert!(
        a.connectors.iter().any(|c| c == "gdrive"),
        "{:?}",
        a.connectors
    );
    assert!(a.disabled, "agent stays disabled");
    assert_eq!(a.name, "Off agent");
}

#[tokio::test]
async fn calendar_connect_enables_connector_and_redirects() {
    let (h, mut b, ws) = setup(true, true).await;
    let page = b.get(&tab(ws, "mkt")).await;
    // Not connected: a connect button, no name field, no rename.
    assert!(!page.body.contains("name=\"name\""), "{}", page.body);
    assert!(!page.body.contains("/rename"));
    assert!(has(&page.body, &en().t("agents-google-calendar-connect")));
    let r = b
        .post(
            &format!("{}/calendar/connect", tab(ws, "mkt")),
            &page.csrf(),
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(!r.location().starts_with("/console/"), "{}", r.location());
    let a = h.agent(ws, "mkt").unwrap();
    assert!(
        a.connectors.iter().any(|c| c == "gcal"),
        "{:?}",
        a.connectors
    );
    // Connecting names nothing and records no calendar.
    assert!(calendars(&h, key(&h, ws, "mkt")).is_empty());
}

// ---- Drive files ---------------------------------------------------------------

#[tokio::test]
async fn drive_files_are_listed_and_selected_ones_removed() {
    let (h, mut b, ws) = setup(true, true).await;
    seed(&h, ws, "other", "Other", &["gdrive"], false).await;
    let ka = key(&h, ws, "mkt");
    let kb = key(&h, ws, "other");
    drive_connected(
        &h,
        ka,
        vec![
            file("f-pick", "Plan.txt", false),
            file("f-made", "Notes.txt", true),
        ],
    );
    drive_connected(&h, kb, vec![file("f-b", "B.txt", false)]);
    let page = b.get(&tab(ws, "mkt")).await;
    assert_eq!(page.status, StatusCode::OK);
    for text in [
        "Plan.txt",
        "Notes.txt",
        &en().t("agents-google-drive-source-picked"),
        &en().t("agents-google-drive-source-created"),
    ] {
        assert!(has(&page.body, text), "{text}");
    }
    assert!(has(&page.body, "https://drive.google.com/open?id=f-pick"));
    assert!(has(&page.body, "https://drive.google.com/open?id=f-made"));
    assert!(page.body.contains("noopener"));
    // The page says removal keeps the file in Drive.
    assert!(has(&page.body, &en().t("agents-google-drive-remove-hint")));

    let r = b
        .post(
            &format!("{}/drive/remove", tab(ws, "mkt")),
            &page.csrf(),
            &[("file", "f-pick"), ("file", "f-b"), ("file", "nope")],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(
        r.location().starts_with(&tab(ws, "mkt")),
        "{}",
        r.location()
    );
    assert_eq!(file_ids(&h, ka), ["f-made"]);
    assert_eq!(file_ids(&h, kb), ["f-b"], "other agent untouched");
    let back = b.get(r.location()).await;
    assert!(
        back.body.contains("still in Google Drive"),
        "flash says files stay"
    );
    assert!(!has(&back.body, "Plan.txt"));
    // One-time flash.
    let again = b.get(r.location()).await;
    assert!(!again.body.contains("still in Google Drive"));
}

#[tokio::test]
async fn drive_list_shows_folders_and_what_a_folder_grants() {
    let (h, mut b, ws) = setup(true, true).await;
    let k = key(&h, ws, "mkt");
    // Connected with nothing yet: the folder hint is already there.
    drive_connected(&h, k, vec![]);
    let empty = b.get(&tab(ws, "mkt")).await;
    assert!(has(&empty.body, &en().t("agents-google-drive-folder-hint")));

    let mut folder = file("d-1", "訂單", false);
    folder.mime_type = "application/vnd.google-apps.folder".into();
    drive_connected(&h, k, vec![folder, file("f-1", "Plan.txt", true)]);
    let page = b.get(&tab(ws, "mkt")).await;
    assert_eq!(page.status, StatusCode::OK);
    for text in [
        "訂單",
        &en().t("agents-google-drive-col-kind"),
        &en().t("agents-google-drive-kind-folder"),
        &en().t("agents-google-drive-kind-file"),
        &en().t("agents-google-drive-folder-hint"),
    ] {
        assert!(has(&page.body, text), "{text}");
    }
    // Removing a folder works like removing a file.
    let r = b
        .post(
            &format!("{}/drive/remove", tab(ws, "mkt")),
            &page.csrf(),
            &[("file", "d-1")],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(file_ids(&h, k), ["f-1"]);
}

#[tokio::test]
async fn drive_disconnect_turns_drive_off() {
    let (h, mut b, ws) = setup(true, true).await;
    seed(&h, ws, "both", "Both", &["gdrive", "gcal"], false).await;
    let k = key(&h, ws, "both");
    drive_connected(&h, k, vec![file("f1", "F1", false)]);
    calendar_connected(&h, k, "Cal");
    let csrf = b.get(&tab(ws, "both")).await.csrf();
    let r = b
        .post(&format!("{}/drive/disconnect", tab(ws, "both")), &csrf, &[])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(r.location().starts_with(&tab(ws, "both")));
    let a = h.agent(ws, "both").unwrap();
    assert!(
        !a.connectors.iter().any(|c| c == "gdrive"),
        "{:?}",
        a.connectors
    );
    assert!(
        a.connectors.iter().any(|c| c == "gcal"),
        "Calendar unaffected"
    );
    assert_eq!(
        fake(&h).state.lock().unwrap().calendar_connected.get(&k),
        Some(&true)
    );
}

#[tokio::test]
async fn calendars_are_renamed_defaulted_removed_and_disconnect_keeps_the_list() {
    let (h, mut b, ws) = setup(true, true).await;
    seed(&h, ws, "cal", "Cal agent", &["gcal", "gdrive"], false).await;
    let k = key(&h, ws, "cal");
    calendar_connected(&h, k, "行銷助理");
    fake(&h)
        .state
        .lock()
        .unwrap()
        .calendars
        .get_mut(&k)
        .unwrap()
        .push(entry(CAL2_ID, "專案 X", false));
    drive_connected(&h, k, vec![]);
    let base = tab(ws, "cal");
    let page = b.get(&base).await;
    assert!(has(&page.body, "行銷助理") && has(&page.body, "專案 X"));
    assert!(has(&page.body, &en().t("agents-google-calendar-save-name")));

    // Invalid and duplicate names: error on the row, nothing changed.
    let long = "長".repeat(1000);
    for (bad, error) in [
        ("   ", "Enter a calendar name of 1 to"),
        (long.as_str(), "Enter a calendar name of 1 to"),
        ("行銷助理", "already has this name"),
    ] {
        let csrf = b.get(&base).await.csrf();
        let r = b
            .post(
                &format!("{base}/calendar/{CAL2_SEG}/rename"),
                &csrf,
                &[("name", bad)],
            )
            .await;
        assert!(r.status.is_client_error(), "{}", r.status);
        assert!(r.body.contains(error), "{bad:?}");
        assert_eq!(calendars(&h, k)[1].name, "專案 X");
    }

    // Rename.
    let csrf = b.get(&base).await.csrf();
    let r = b
        .post(
            &format!("{base}/calendar/{CAL2_SEG}/rename"),
            &csrf,
            &[("name", "專案 Y")],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(r.location().starts_with(&base));
    assert_eq!(calendars(&h, k)[1].name, "專案 Y");
    let back = b.get(r.location()).await;
    assert!(has(&back.body, "專案 Y"));
    assert!(back.body.contains("is now called"), "saved message");

    // Set default.
    let r = b
        .post(
            &format!("{base}/calendar/{CAL2_SEG}/default"),
            &back.csrf(),
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let cals = calendars(&h, k);
    assert!(!cals[0].is_default && cals[1].is_default);
    let back = b.get(r.location()).await;
    assert!(has(
        &back.body,
        &en().t("agents-google-flash-calendar-default")
    ));

    // Disconnect: Calendar off, Drive untouched, the list stays.
    let r = b
        .post(&format!("{base}/calendar/disconnect"), &back.csrf(), &[])
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert!(r.location().starts_with(&base));
    let a = h.agent(ws, "cal").unwrap();
    assert!(!a.connectors.iter().any(|c| c == "gcal"));
    assert!(
        a.connectors.iter().any(|c| c == "gdrive"),
        "Drive unaffected"
    );
    let back = b.get(r.location()).await;
    assert!(back.body.contains("stays in your Google Calendar"));
    assert_eq!(calendars(&h, k).len(), 2);
    assert!(has(&back.body, "行銷助理") && has(&back.body, "專案 Y"));
    assert!(
        !back.body.contains("/rename"),
        "no rename while disconnected"
    );
    assert!(back.body.contains(&format!("/calendar/{CAL_SEG}/remove")));
    assert!(back.body.contains(&format!("/calendar/{CAL_SEG}/default")));

    // Remove while disconnected: the other one remains (and is the default).
    let r = b
        .post(
            &format!("{base}/calendar/{CAL2_SEG}/remove"),
            &back.csrf(),
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let cals = calendars(&h, k);
    assert_eq!(cals.len(), 1);
    assert!(cals[0].is_default && cals[0].calendar_id == CAL_ID);
    let back = b.get(r.location()).await;
    assert!(has(
        &back.body,
        &en().t("agents-google-flash-calendar-removed")
    ));
    assert!(!has(&back.body, "專案 Y"));
}

#[tokio::test]
async fn unknown_calendars_are_not_found() {
    let (h, mut b, ws) = setup(true, true).await;
    seed(&h, ws, "cal", "Cal agent", &["gcal"], false).await;
    let k = key(&h, ws, "cal");
    calendar_connected(&h, k, "行銷助理");
    let csrf = b.get(&tab(ws, "cal")).await.csrf();
    for action in ["rename", "default", "remove"] {
        let r = b
            .post(
                &format!(
                    "{}/calendar/other%40group.calendar.google.com/{action}",
                    tab(ws, "cal")
                ),
                &csrf,
                &[("name", "X")],
            )
            .await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{action}");
    }
    assert_eq!(calendars(&h, k).len(), 1);
}

// ---- CSRF ----------------------------------------------------------------------

#[tokio::test]
async fn actions_without_csrf_are_rejected() {
    let (h, mut b, ws) = setup(true, true).await;
    seed(&h, ws, "x", "X", &["gdrive", "gcal"], false).await;
    let k = key(&h, ws, "x");
    drive_connected(&h, k, vec![file("f1", "F1", false)]);
    calendar_connected(&h, k, "Cal");
    for action in [
        "drive/connect",
        "drive/pick",
        "drive/remove",
        "drive/disconnect",
        "calendar/connect",
        "calendar/cal1%40group.calendar.google.com/rename",
        "calendar/cal1%40group.calendar.google.com/default",
        "calendar/cal1%40group.calendar.google.com/remove",
        "calendar/disconnect",
    ] {
        let r = b
            .post_raw(
                &format!("{}/{action}", tab(ws, "x")),
                &[("file", "f1"), ("name", "Changed")],
                Some(ORIGIN),
            )
            .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{action}");
        let r = b
            .post_raw(
                &format!("{}/{action}", tab(ws, "x")),
                &[("csrf", "forged"), ("file", "f1"), ("name", "Changed")],
                Some(ORIGIN),
            )
            .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{action} forged");
    }
    assert_eq!(file_ids(&h, k), ["f1"]);
    assert_eq!(cal_name(&h, k).as_deref(), Some("Cal"));
    let a = h.agent(ws, "x").unwrap();
    assert!(a.connectors.iter().any(|c| c == "gdrive"));
    assert!(a.connectors.iter().any(|c| c == "gcal"));
}

// ---- tools tab never changes connectors ----------------------------------------

#[tokio::test]
async fn tools_tab_save_keeps_connectors() {
    let (h, mut b, ws) = setup(true, true).await;
    seed(&h, ws, "d", "D", &["gdrive", "gcal"], false).await;
    let k = key(&h, ws, "d");
    drive_connected(&h, k, vec![file("f1", "F1", false)]);
    let url = format!("/console/w/{ws}/agents/d");
    let tools = b.get(&format!("{url}/tools")).await;
    assert_eq!(tools.status, StatusCode::OK);
    assert!(
        !tools.body.contains("name=\"connectors\""),
        "tools tab has no connector fields"
    );
    for fields in [
        vec![("section", "tools"), ("network", "egress")],
        // Even a forged connectors field does not change them.
        vec![
            ("section", "tools"),
            ("network", "none"),
            ("connectors", ""),
        ],
    ] {
        let csrf = b.get(&format!("{url}/tools")).await.csrf();
        let r = b.post(&url, &csrf, &fields).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
        b.get(r.location()).await;
        let a = h.agent(ws, "d").unwrap();
        assert!(
            a.connectors.iter().any(|c| c == "gdrive"),
            "{:?}",
            a.connectors
        );
        assert!(
            a.connectors.iter().any(|c| c == "gcal"),
            "{:?}",
            a.connectors
        );
    }
    assert_eq!(h.agent(ws, "d").unwrap().network, NetworkMode::None);
    assert_eq!(file_ids(&h, k), ["f1"]);
    assert_eq!(
        fake(&h).state.lock().unwrap().drive_connected.get(&k),
        Some(&true)
    );
}

// ---- ?google= outcomes ---------------------------------------------------------

#[tokio::test]
async fn known_outcomes_show_messages_unknown_ones_nothing() {
    let (h, mut b, ws) = setup(true, true).await;
    let k = key(&h, ws, "mkt");
    let tr = en();
    let base = b.get(&tab(ws, "mkt")).await.body;
    let results = [
        "agents-google-result-drive-connected",
        "agents-google-result-drive-files-added",
        "agents-google-result-drive-cancelled",
        "agents-google-result-drive-error",
        "agents-google-result-calendar-cancelled",
        "agents-google-result-calendar-error",
    ];
    for key in results {
        assert!(!has(&base, &tr.t(key)), "{key} without outcome");
    }
    let r = b
        .get(&format!("{}?google=drive-cancelled", tab(ws, "mkt")))
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(has(&r.body, &tr.t("agents-google-result-drive-cancelled")));
    let r = b
        .get(&format!("{}?google=calendar-cancelled", tab(ws, "mkt")))
        .await;
    assert!(has(
        &r.body,
        &tr.t("agents-google-result-calendar-cancelled")
    ));

    calendar_connected(&h, k, "團隊行程");
    let r = b
        .get(&format!("{}?google=calendar-connected", tab(ws, "mkt")))
        .await;
    assert!(r.body.contains("Google Calendar is connected"));
    assert!(has(&r.body, "團隊行程"), "the calendar is listed");

    for bogus in [
        "%3Cscript%3Ealert(1)%3C%2Fscript%3E",
        "xyzzy-unknown-outcome",
        "drive-connected%22%3E%3Cb%3Einjected",
    ] {
        let r = b.get(&format!("{}?google={bogus}", tab(ws, "mkt"))).await;
        assert_eq!(r.status, StatusCode::OK, "{bogus}");
        // Raw markup from the query never reaches the page.
        for needle in ["<script>alert(1)", "<b>injected", "\"><b>"] {
            assert!(!r.body.contains(needle), "{needle} echoed raw for {bogus}");
        }
        // Outside the (percent-encoded) current-URL field of the language
        // form, nothing from the query appears at all.
        let visible = strip_next_fields(&r.body);
        for needle in ["alert(1)", "xyzzy-unknown-outcome", "injected"] {
            if let Some(i) = visible.find(needle) {
                panic!(
                    "{needle} echoed for {bogus}: …{}…",
                    &visible[i.saturating_sub(200)..(i + 80).min(visible.len())]
                );
            }
        }
        for key in results {
            assert!(!has(&r.body, &tr.t(key)), "{key} for {bogus}");
        }
        assert!(!r.body.contains("Google Calendar is connected"));
    }
}

/// The body without the values of hidden `next` fields (the language form
/// carries the current URL, percent-encoded).
fn strip_next_fields(body: &str) -> String {
    let marker = "name=\"next\" value=\"";
    let mut out = String::new();
    let mut rest = body;
    while let Some(i) = rest.find(marker) {
        let start = i + marker.len();
        out.push_str(&rest[..start]);
        let end = rest[start..].find('"').map_or(rest.len(), |e| start + e);
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

// ---- gdrive-share-link 6.1 / 6.2: link sharing default and badges ----------------

fn shared_file(id: &str, name: &str) -> DriveFileView {
    DriveFileView {
        link_shared: true,
        ..file(id, name, true)
    }
}

async fn link_sharing_default(h: &Harness, ws: TenantId, k: AgentKey) -> Option<bool> {
    h.store
        .tenant(ws)
        .drive_link_sharing_default(k)
        .await
        .unwrap()
}

/// Whether the tab's "share by link" checkbox is checked.
fn sharing_checked(body: &str) -> bool {
    let start = body
        .find("name=\"enabled\" value=\"1\"")
        .expect("page has the link sharing checkbox");
    body[start..].split('>').next().unwrap().contains("checked")
}

/// Spec "預設公開設定": on for a new agent, explained in the tab, switched
/// off and on again with a POST; the setting applies to this agent only.
#[tokio::test]
async fn link_sharing_default_is_shown_and_toggled() {
    let (h, mut b, ws) = setup(true, false).await;
    seed(&h, ws, "img", "Img", &["gdrive"], false).await;
    let k = key(&h, ws, "img");
    let other = key(&h, ws, "mkt");
    drive_connected(&h, k, vec![]);
    assert_eq!(link_sharing_default(&h, ws, k).await, Some(true));

    b.accept_language = Some("zh-TW".into());
    let page = b.get(&tab(ws, "img")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(has(&page.body, "預設公開"), "zh-Hant title");
    assert!(
        has(&page.body, "任何拿到連結的人都能檢視"),
        "the tab explains who can view"
    );
    assert!(page.body.contains("/drive/link-sharing"));
    assert!(sharing_checked(&page.body), "on by default");

    // Turn it off (checkbox absent).
    let r = b
        .post(
            &format!("{}/drive/link-sharing", tab(ws, "img")),
            &page.csrf(),
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(
        r.location().starts_with(&tab(ws, "img")),
        "{}",
        r.location()
    );
    assert_eq!(link_sharing_default(&h, ws, k).await, Some(false));
    assert_eq!(
        link_sharing_default(&h, ws, other).await,
        Some(true),
        "other agent untouched"
    );
    let back = b.get(r.location()).await;
    assert!(has(&back.body, "已關閉預設公開"), "flash");
    assert!(!sharing_checked(&back.body));

    // And on again.
    let r = b
        .post(
            &format!("{}/drive/link-sharing", tab(ws, "img")),
            &back.csrf(),
            &[("enabled", "1")],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(link_sharing_default(&h, ws, k).await, Some(true));
    assert!(sharing_checked(&b.get(&tab(ws, "img")).await.body));
}

/// The toggle is shown before Drive is connected too (it applies once the
/// agent creates files).
#[tokio::test]
async fn link_sharing_default_is_offered_without_a_connection() {
    let (_h, mut b, ws) = setup(true, false).await;
    let page = b.get(&tab(ws, "mkt")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("/drive/link-sharing"));
    assert!(has(
        &page.body,
        &en().t("agents-google-drive-link-sharing-hint")
    ));
}

#[tokio::test]
async fn link_sharing_default_needs_csrf_and_a_known_agent() {
    let (h, mut b, ws) = setup(true, false).await;
    let k = key(&h, ws, "mkt");
    let path = format!("{}/drive/link-sharing", tab(ws, "mkt"));
    let r = b.post_raw(&path, &[], Some(ORIGIN)).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = b.post_raw(&path, &[("csrf", "forged")], Some(ORIGIN)).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        link_sharing_default(&h, ws, k).await,
        Some(true),
        "unchanged"
    );

    // Another workspace's agent is not found and keeps its setting.
    let other_ws = h.workspace("Other", "9999").await;
    seed(&h, other_ws, "theirs", "Theirs", &["gdrive"], false).await;
    let theirs = key(&h, other_ws, "theirs");
    let csrf = b.get(&tab(ws, "mkt")).await.csrf();
    let r = b
        .post(
            &format!("{}/drive/link-sharing", tab(other_ws, "theirs")),
            &csrf,
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(link_sharing_default(&h, other_ws, theirs).await, Some(true));
    let r = b
        .post(
            &format!("{}/drive/link-sharing", tab(ws, "nope")),
            &csrf,
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn link_sharing_default_is_not_offered_without_drive() {
    let (_h, mut b, ws) = setup(false, true).await;
    let page = b.get(&tab(ws, "mkt")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(!page.body.contains("/drive/link-sharing"));
    let r = b
        .post(
            &format!("{}/drive/link-sharing", tab(ws, "mkt")),
            &page.csrf(),
            &[],
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
}

/// Spec "清單標示已公開": the two shared images carry the badge, the
/// private file does not.
#[tokio::test]
async fn shared_files_carry_the_badge() {
    let (h, mut b, ws) = setup(true, false).await;
    let k = key(&h, ws, "mkt");
    drive_connected(
        &h,
        k,
        vec![
            shared_file("img-1", "cat-1.png"),
            shared_file("img-2", "cat-2.png"),
            file("doc-1", "private-notes.txt", true),
        ],
    );
    b.accept_language = Some("zh-TW".into());
    let page = b.get(&tab(ws, "mkt")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(page.body.matches("data-shared=\"link\"").count(), 2);
    let row = |name: &str| {
        let start = page
            .body
            .find(&format!(">{name}</label>"))
            .unwrap_or_else(|| panic!("{name} listed"));
        let end = page.body[start..].find("</tr>").unwrap() + start;
        page.body[start..end].to_owned()
    };
    for name in ["cat-1.png", "cat-2.png"] {
        assert!(has(&row(name), "已公開"), "{name} has the badge");
    }
    assert!(
        !has(&row("private-notes.txt"), "已公開"),
        "private file has none"
    );

    b.accept_language = None;
    let page = b.get(&tab(ws, "mkt")).await;
    assert_eq!(
        page.body
            .matches(&esc(&en().t("agents-google-drive-shared-badge")))
            .count(),
        2
    );
}

// ---- gdrive-share-link 6.1: security log ------------------------------------------

/// Spec security-audit-log "關閉預設公開": one event with time, kind, the
/// member's user id, tenant, agent, new value and client IP. Saving the
/// same value again records nothing.
#[tokio::test]
async fn link_sharing_default_change_is_recorded_with_client_ip() {
    use agents_store::{SecurityEventFilter, SecurityEventKind};
    use std::net::IpAddr;
    let h = Harness::build_with(
        None,
        true,
        false,
        agents_core::config::RateLimitsConfig::default(),
        true,
    )
    .await;
    let ws = h.workspace("Acme", OWNER).await;
    seed(&h, ws, "mkt", "行銷助理", &["gdrive"], false).await;
    let ip: IpAddr = "203.0.113.9".parse().unwrap();
    let router = h.router.clone().layer(axum::middleware::from_fn(
        move |mut req: axum::extract::Request, next: axum::middleware::Next| async move {
            req.extensions_mut().insert(crate::edge::ClientIp(ip));
            next.run(req).await
        },
    ));
    let mut b = Browser {
        router,
        cookies: BTreeMap::new(),
        accept_language: None,
    };
    let resp = b.login(&h, OWNER, "Mei").await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);

    let filter = SecurityEventFilter {
        kind: Some(SecurityEventKind::DriveLinkSharingDefaultChanged),
        limit: Some(100),
        ..SecurityEventFilter::default()
    };
    let path = format!("{}/drive/link-sharing", tab(ws, "mkt"));
    let csrf = b.get(&tab(ws, "mkt")).await.csrf();
    // Saving the current value (on) is not a change.
    let r = b.post(&path, &csrf, &[("enabled", "1")]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let r = b.post(&path, &csrf, &[]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let mut found = Vec::new();
    for _ in 0..200 {
        found = h.store.security_events().query(&filter).await.unwrap();
        if !found.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let found_again = h.store.security_events().query(&filter).await.unwrap();
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found_again.len(), 1, "no event for an unchanged value");
    let e = &found[0];
    assert_eq!(e.tenant, Some(ws));
    assert_eq!(e.actor_user_id.as_deref(), Some(OWNER));
    assert_eq!(e.client_ip, Some(ip));
    assert_eq!(e.subject.as_deref(), Some("mkt"));
    assert_eq!(e.detail.agent.as_deref(), Some("mkt"));
    assert_eq!(e.detail.link_sharing, Some(false));
}
