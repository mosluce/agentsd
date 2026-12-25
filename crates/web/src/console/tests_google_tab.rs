//! connectors-to-console 4.2–4.4: the agent page's "Google services" tab
//! over a fake [`GoogleConnectors`] (the real one is tested in agentsd).

use std::collections::HashMap;

use agents_core::{AgentKey, AgentSpec, TenantId};
use async_trait::async_trait;

use super::super::{
    CalendarEntry, CalendarState, DriveDisconnected, DriveFileView, DriveListQuery, DriveState,
    GoogleConnectors, GoogleError,
};
use super::*;

/// In-memory Google connectors: per-agent state and a call log. Connect
/// enables the agent's connector through the directory, disconnect turns
/// it off, like the daemon's implementation.
pub(super) struct FakeGoogle {
    drive: bool,
    calendar: bool,
    directory: Arc<AgentDirectory>,
    pub state: Mutex<FakeState>,
}

#[derive(Default)]
pub(super) struct FakeState {
    pub drive_connected: HashMap<AgentKey, bool>,
    pub files: HashMap<AgentKey, Vec<DriveFileView>>,
    pub calendar_connected: HashMap<AgentKey, bool>,
    /// Recorded calendars, oldest first (kept after disconnecting).
    pub calendars: HashMap<AgentKey, Vec<CalendarEntry>>,
    pub calls: Vec<String>,
    /// Returned (once) by the next calendar rename.
    pub rename_error: Option<GoogleError>,
}

impl FakeGoogle {
    pub fn new(drive: bool, calendar: bool, directory: Arc<AgentDirectory>) -> Self {
        Self {
            drive,
            calendar,
            directory,
            state: Mutex::new(FakeState::default()),
        }
    }

    pub fn calls(&self) -> Vec<String> {
        self.state.lock().unwrap().calls.clone()
    }

    fn log(&self, call: String) {
        self.state.lock().unwrap().calls.push(call);
    }

    async fn set_connector(&self, agent: &AgentSpec, id: &str, on: bool) {
        if on {
            self.directory
                .enable_connector(agent.tenant_id, agent.key, id)
                .await
                .unwrap();
        } else {
            self.directory
                .disable_connector(agent.tenant_id, agent.key, id)
                .await
                .unwrap();
        }
    }
}

#[async_trait]
impl GoogleConnectors for FakeGoogle {
    fn drive_available(&self) -> bool {
        self.drive
    }

    fn calendar_available(&self) -> bool {
        self.calendar
    }

    async fn drive_state(
        &self,
        agent: &AgentSpec,
        list: &DriveListQuery,
    ) -> Result<DriveState, GoogleError> {
        let s = self.state.lock().unwrap();
        Ok(DriveState {
            enabled: agent.has_connector("gdrive"),
            connected: s.drive_connected.get(&agent.key).copied().unwrap_or(false),
            ..list.apply(s.files.get(&agent.key).cloned().unwrap_or_default())
        })
    }

    async fn calendar_state(&self, agent: &AgentSpec) -> Result<CalendarState, GoogleError> {
        let s = self.state.lock().unwrap();
        Ok(CalendarState {
            enabled: agent.has_connector("gcal"),
            connected: s
                .calendar_connected
                .get(&agent.key)
                .copied()
                .unwrap_or(false),
            calendars: s.calendars.get(&agent.key).cloned().unwrap_or_default(),
        })
    }

    async fn drive_connect(
        &self,
        agent: &AgentSpec,
        user_id: &str,
        return_to: &str,
    ) -> Result<String, GoogleError> {
        self.set_connector(agent, "gdrive", true).await;
        self.log(format!("drive_connect {} {user_id} {return_to}", agent.id));
        Ok(format!(
            "https://agents.example.com/drive/connect?t=fake-{}",
            agent.id
        ))
    }

    async fn drive_add_files(
        &self,
        agent: &AgentSpec,
        user_id: &str,
        return_to: &str,
    ) -> Result<String, GoogleError> {
        if !self
            .state
            .lock()
            .unwrap()
            .drive_connected
            .get(&agent.key)
            .copied()
            .unwrap_or(false)
        {
            return Err(GoogleError::NotConnected);
        }
        self.log(format!(
            "drive_add_files {} {user_id} {return_to}",
            agent.id
        ));
        Ok(format!(
            "https://agents.example.com/drive/picker?t=fake-{}",
            agent.id
        ))
    }

    async fn drive_remove_files(
        &self,
        agent: &AgentSpec,
        file_ids: &[String],
    ) -> Result<u64, GoogleError> {
        let mut s = self.state.lock().unwrap();
        s.calls
            .push(format!("drive_remove {} {}", agent.id, file_ids.join(",")));
        let files = s.files.entry(agent.key).or_default();
        let before = files.len();
        files.retain(|f| !file_ids.contains(&f.id));
        Ok((before - files.len()) as u64)
    }

    async fn drive_disconnect(&self, agent: &AgentSpec) -> Result<DriveDisconnected, GoogleError> {
        let had = {
            let mut s = self.state.lock().unwrap();
            s.calls.push(format!("drive_disconnect {}", agent.id));
            s.files.remove(&agent.key);
            s.drive_connected.remove(&agent.key).unwrap_or(false)
        };
        self.set_connector(agent, "gdrive", false).await;
        Ok(DriveDisconnected {
            had_credential: had,
            revocation_failed: false,
        })
    }

    async fn calendar_connect(
        &self,
        agent: &AgentSpec,
        user_id: &str,
        return_to: &str,
    ) -> Result<String, GoogleError> {
        self.set_connector(agent, "gcal", true).await;
        self.log(format!(
            "calendar_connect {} {user_id} {return_to}",
            agent.id
        ));
        Ok(format!(
            "https://agents.example.com/calendar/connect?t=fake-{}",
            agent.id
        ))
    }

    async fn calendar_rename(
        &self,
        agent: &AgentSpec,
        calendar_id: &str,
        name: &str,
    ) -> Result<String, GoogleError> {
        let mut s = self.state.lock().unwrap();
        s.calls
            .push(format!("calendar_rename {} {calendar_id} {name}", agent.id));
        let known = s
            .calendars
            .entry(agent.key)
            .or_default()
            .iter()
            .any(|c| c.calendar_id == calendar_id);
        if !known {
            return Err(GoogleError::CalendarNotFound);
        }
        if let Some(e) = s.rename_error.take() {
            return Err(e);
        }
        let list = s.calendars.entry(agent.key).or_default();
        if list
            .iter()
            .any(|c| c.calendar_id != calendar_id && c.name == name)
        {
            return Err(GoogleError::DuplicateName);
        }
        let entry = list.iter_mut().find(|c| c.calendar_id == calendar_id);
        entry.expect("checked above").name = name.to_owned();
        Ok(name.to_owned())
    }

    async fn calendar_set_default(
        &self,
        agent: &AgentSpec,
        calendar_id: &str,
    ) -> Result<(), GoogleError> {
        let mut s = self.state.lock().unwrap();
        s.calls
            .push(format!("calendar_default {} {calendar_id}", agent.id));
        let list = s.calendars.entry(agent.key).or_default();
        if !list.iter().any(|c| c.calendar_id == calendar_id) {
            return Err(GoogleError::CalendarNotFound);
        }
        for c in list.iter_mut() {
            c.is_default = c.calendar_id == calendar_id;
        }
        Ok(())
    }

    async fn calendar_remove(
        &self,
        agent: &AgentSpec,
        calendar_id: &str,
    ) -> Result<(), GoogleError> {
        let mut s = self.state.lock().unwrap();
        s.calls
            .push(format!("calendar_remove {} {calendar_id}", agent.id));
        let list = s.calendars.entry(agent.key).or_default();
        let Some(i) = list.iter().position(|c| c.calendar_id == calendar_id) else {
            return Err(GoogleError::CalendarNotFound);
        };
        let removed = list.remove(i);
        if removed.is_default
            && let Some(first) = list.first_mut()
        {
            first.is_default = true;
        }
        Ok(())
    }

    async fn calendar_disconnect(&self, agent: &AgentSpec) -> Result<bool, GoogleError> {
        let had = {
            let mut s = self.state.lock().unwrap();
            s.calls.push(format!("calendar_disconnect {}", agent.id));
            s.calendar_connected.remove(&agent.key).unwrap_or(false)
        };
        self.set_connector(agent, "gcal", false).await;
        Ok(had)
    }
}

// ----- tests -----------------------------------------------------------------------

/// Mei (OWNER) with workspace "Acme" and the agent `writer` (no connectors).
async fn setup(drive: bool, calendar: bool) -> (Harness, Browser, TenantId) {
    let h = Harness::with_google(drive, calendar).await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let csrf = b.get(&format!("/console/w/{ws}/agents/new")).await.csrf();
    let resp = b
        .post(
            &format!("/console/w/{ws}/agents"),
            &csrf,
            &agent_fields("Writer", "writer", "claude-sonnet-5-5"),
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    b.get(resp.location()).await; // drop the "created" flash
    (h, b, ws)
}

fn tab(ws: TenantId) -> String {
    format!("/console/w/{ws}/agents/writer/google")
}

fn spec(h: &Harness, ws: TenantId) -> AgentSpec {
    h.directory
        .by_slug(ws, &agents_core::AgentId::new("writer").unwrap())
        .unwrap()
}

fn fake(h: &Harness) -> &FakeGoogle {
    h.google.as_deref().expect("platform offers Google")
}

#[tokio::test]
async fn tab_follows_the_platform_services() {
    let tr = Tr::new(Lang::En);
    // Neither service: four tabs, the URL is a 404.
    let (_h, mut b, ws) = setup(false, false).await;
    let page = b.get(&format!("/console/w/{ws}/agents/writer")).await;
    assert!(!page.body.contains(&tab(ws)), "no tab link");
    assert_eq!(page.body.matches("<nav class=\"tabs\"").count(), 1);
    assert_eq!(b.get(&tab(ws)).await.status, StatusCode::NOT_FOUND);

    // Drive only: the tab shows Drive and never mentions Calendar.
    let (_h, mut b, ws) = setup(true, false).await;
    let page = b.get(&format!("/console/w/{ws}/agents/writer/tools")).await;
    assert!(page.body.contains(&format!("href=\"{}\"", tab(ws))));
    let page = b.get(&tab(ws)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(has(&page.body, &tr.t("agents-google-drive-title")));
    assert!(!page.body.contains("Google Calendar"), "{}", page.body);
    assert!(page.body.contains("aria-current=\"page\""));

    // Both.
    let (_h, mut b, ws) = setup(true, true).await;
    let page = b.get(&tab(ws)).await;
    assert!(has(&page.body, &tr.t("agents-google-drive-title")));
    assert!(has(&page.body, &tr.t("agents-google-calendar-title")));
}

#[tokio::test]
async fn other_tenants_agents_are_not_found() {
    let (h, _b, _ws) = setup(true, true).await;
    let other = h.workspace("Other", OTHER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let csrf = b.get("/console/workspaces").await.csrf();
    let url = format!("/console/w/{other}/agents/writer/google");
    assert_eq!(b.get(&url).await.status, StatusCode::NOT_FOUND);
    let resp = b.post(&format!("{url}/drive/connect"), &csrf, &[]).await;
    assert_eq!(resp.status, StatusCode::NOT_FOUND);
    assert!(fake(&h).calls().is_empty());
}

#[tokio::test]
async fn drive_connect_enables_and_redirects_to_the_signed_link() {
    let (h, mut b, ws) = setup(true, true).await;
    assert!(!spec(&h, ws).has_connector("gdrive"));
    let page = b.get(&tab(ws)).await;
    let resp = b
        .post(&format!("{}/drive/connect", tab(ws)), &page.csrf(), &[])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert_eq!(
        resp.location(),
        "https://agents.example.com/drive/connect?t=fake-writer"
    );
    assert_eq!(
        fake(&h).calls(),
        [format!("drive_connect writer {OWNER} {}", tab(ws))]
    );
    assert!(spec(&h, ws).has_connector("gdrive"));
}

#[tokio::test]
async fn actions_need_the_csrf_token() {
    let (h, mut b, ws) = setup(true, true).await;
    b.get(&tab(ws)).await;
    for action in ["drive/connect", "drive/disconnect", "calendar/connect"] {
        let resp = b
            .post_raw(&format!("{}/{action}", tab(ws)), &[], Some(ORIGIN))
            .await;
        assert_eq!(resp.status, StatusCode::BAD_REQUEST, "{action}");
    }
    assert!(fake(&h).calls().is_empty());
}

#[tokio::test]
async fn connection_outcomes_are_shown_and_unknown_ones_ignored() {
    let tr = Tr::new(Lang::En);
    let (_h, mut b, ws) = setup(true, true).await;
    for (q, key) in [
        (
            "drive-files-added",
            "agents-google-result-drive-files-added",
        ),
        ("drive-cancelled", "agents-google-result-drive-cancelled"),
        ("drive-error", "agents-google-result-drive-error"),
        (
            "calendar-cancelled",
            "agents-google-result-calendar-cancelled",
        ),
    ] {
        let page = b.get(&format!("{}?google={q}", tab(ws))).await;
        assert!(has(&page.body, &tr.t(key)), "{q}");
    }
    for q in ["nope", "%3Cscript%3E", ""] {
        let page = b.get(&format!("{}?google={q}", tab(ws))).await;
        assert_eq!(page.status, StatusCode::OK);
        assert!(!page.body.contains("id=\"google-result\""), "{q}");
        assert!(!page.body.contains("<script>"), "{q}");
    }
}

#[tokio::test]
async fn drive_files_are_listed_and_removed() {
    let tr = Tr::new(Lang::En);
    let (h, mut b, ws) = setup(true, false).await;
    let key = spec(&h, ws).key;
    {
        let mut s = fake(&h).state.lock().unwrap();
        s.drive_connected.insert(key, true);
        s.files.insert(
            key,
            vec![
                DriveFileView {
                    id: "f1".into(),
                    name: "Q4 預算.xlsx".into(),
                    mime_type: "x".into(),
                    created_by_agent: false,
                    link_shared: false,
                    added_at: "2026-11-02T00:00:00Z".parse().unwrap(),
                },
                DriveFileView {
                    id: "f2".into(),
                    name: "Notes".into(),
                    mime_type: "x".into(),
                    created_by_agent: true,
                    link_shared: false,
                    added_at: "2026-11-05T00:00:00Z".parse().unwrap(),
                },
            ],
        );
    }
    let page = b.get(&tab(ws)).await;
    assert!(has(&page.body, "Q4 預算.xlsx"));
    assert!(has(&page.body, &tr.t("agents-google-drive-source-picked")));
    assert!(has(&page.body, &tr.t("agents-google-drive-source-created")));
    assert!(
        page.body
            .contains("href=\"https://drive.google.com/open?id=f1\"")
    );
    assert!(page.body.contains("name=\"file\" value=\"f2\""));
    assert!(has(&page.body, &tr.t("agents-google-drive-remove-hint")));
    assert!(
        page.body
            .contains(&format!("action=\"{}/drive/pick\"", tab(ws)))
    );

    // Nothing selected.
    let resp = b
        .post(&format!("{}/drive/remove", tab(ws)), &page.csrf(), &[])
        .await;
    // Back to the (default) view, at the Drive section.
    assert_eq!(resp.location(), format!("{}#drive", tab(ws)));
    let page = b.get(&tab(ws)).await;
    assert!(has(&page.body, &tr.t("agents-google-flash-none-selected")));

    // Remove f1 (an invalid id is dropped before the backend).
    let resp = b
        .post(
            &format!("{}/drive/remove", tab(ws)),
            &page.csrf(),
            &[("file", "f1"), ("file", "../x")],
        )
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert!(
        fake(&h)
            .calls()
            .contains(&"drive_remove writer f1".to_owned())
    );
    let page = b.get(&tab(ws)).await;
    assert!(!has(&page.body, "Q4 預算.xlsx"));
    assert!(has(
        &page.body,
        &tr.msg(&Message::new("agents-google-flash-removed").num("count", 1))
    ));
}

#[tokio::test]
async fn add_files_without_a_connection_says_so() {
    let tr = Tr::new(Lang::En);
    let (_h, mut b, ws) = setup(true, false).await;
    let page = b.get(&tab(ws)).await;
    assert!(has(&page.body, &tr.t("agents-google-drive-connect")));
    let resp = b
        .post(&format!("{}/drive/pick", tab(ws)), &page.csrf(), &[])
        .await;
    assert_eq!(resp.location(), tab(ws));
    let page = b.get(&tab(ws)).await;
    assert!(has(&page.body, &tr.t("agents-google-flash-not-connected")));
}

#[tokio::test]
async fn drive_disconnect_turns_drive_off() {
    let tr = Tr::new(Lang::En);
    let (h, mut b, ws) = setup(true, false).await;
    let page = b.get(&tab(ws)).await;
    b.post(&format!("{}/drive/connect", tab(ws)), &page.csrf(), &[])
        .await;
    fake(&h)
        .state
        .lock()
        .unwrap()
        .drive_connected
        .insert(spec(&h, ws).key, true);
    let page = b.get(&tab(ws)).await;
    let resp = b
        .post(&format!("{}/drive/disconnect", tab(ws)), &page.csrf(), &[])
        .await;
    assert_eq!(resp.location(), tab(ws));
    assert!(!spec(&h, ws).has_connector("gdrive"));
    let page = b.get(&tab(ws)).await;
    assert!(has(
        &page.body,
        &tr.t("agents-google-flash-drive-disconnected")
    ));
    assert!(has(&page.body, &tr.t("agents-google-drive-connect")));
}

/// A calendar as the fake records it.
pub(super) fn entry(id: &str, name: &str, is_default: bool) -> CalendarEntry {
    CalendarEntry {
        calendar_id: id.into(),
        name: name.into(),
        is_default,
    }
}

/// Records `calendars` for `writer` (and the connection state).
fn seed(h: &Harness, ws: TenantId, connected: bool, calendars: Vec<CalendarEntry>) {
    let key = spec(h, ws).key;
    let mut s = fake(h).state.lock().unwrap();
    if connected {
        s.calendar_connected.insert(key, true);
    }
    s.calendars.insert(key, calendars);
}

fn calendars_of(h: &Harness, ws: TenantId) -> Vec<CalendarEntry> {
    let key = spec(h, ws).key;
    fake(h)
        .state
        .lock()
        .unwrap()
        .calendars
        .get(&key)
        .cloned()
        .unwrap_or_default()
}

/// Calendar ids as Google issues them, and as the page puts them in a path.
const PROJECT_ID: &str = "proj@group.calendar.google.com";
const PROJECT_SEG: &str = "proj%40group.calendar.google.com";
const WORK_ID: &str = "work@group.calendar.google.com";
const WORK_SEG: &str = "work%40group.calendar.google.com";

#[tokio::test]
async fn calendar_connect_has_no_name_field_and_just_goes_to_google() {
    let tr = Tr::new(Lang::En);
    let (h, mut b, ws) = setup(false, true).await;
    let page = b.get(&tab(ws)).await;
    assert!(!page.body.contains("name=\"name\""), "{}", page.body);
    assert!(has(&page.body, &tr.t("agents-google-calendar-hint")));
    assert!(has(&page.body, &tr.t("agents-google-calendar-list-empty")));
    assert!(
        page.body
            .contains(&format!("action=\"{}/calendar/connect\"", tab(ws)))
    );
    let resp = b
        .post(&format!("{}/calendar/connect", tab(ws)), &page.csrf(), &[])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(
        resp.location(),
        "https://agents.example.com/calendar/connect?t=fake-writer"
    );
    assert_eq!(
        fake(&h).calls(),
        [format!("calendar_connect writer {OWNER} {}", tab(ws))]
    );
    assert!(spec(&h, ws).has_connector("gcal"));
}

#[tokio::test]
async fn connected_calendars_are_listed_with_their_actions() {
    let tr = Tr::new(Lang::En);
    let (h, mut b, ws) = setup(false, true).await;
    seed(
        &h,
        ws,
        true,
        vec![
            entry(WORK_ID, "行程", true),
            entry(PROJECT_ID, "專案 X", false),
        ],
    );
    let page = b
        .get(&format!("{}?google=calendar-connected", tab(ws)))
        .await;
    assert!(has(
        &page.body,
        &tr.t("agents-google-result-calendar-connected")
    ));
    assert!(page.body.contains("value=\"行程\"") && page.body.contains("value=\"專案 X\""));
    // One default badge; "make default" only on the other row.
    assert_eq!(page.body.matches("badge badge--success").count(), 1);
    assert!(!page.body.contains(&format!("/calendar/{WORK_SEG}/default")));
    assert!(page.body.contains(&format!(
        "action=\"{}/calendar/{PROJECT_SEG}/default\"",
        tab(ws)
    )));
    for action in ["rename", "remove"] {
        for seg in [WORK_SEG, PROJECT_SEG] {
            assert!(
                page.body
                    .contains(&format!("action=\"{}/calendar/{seg}/{action}\"", tab(ws))),
                "{action} {seg}"
            );
        }
    }
    assert!(has(&page.body, &tr.t("agents-google-calendar-remove-hint")));
    // Connected: no "connect" form.
    assert!(!page.body.contains("/calendar/connect"));
}

#[tokio::test]
async fn a_calendar_can_be_renamed_and_bad_names_are_rejected_in_place() {
    let tr = Tr::new(Lang::En);
    let (h, mut b, ws) = setup(false, true).await;
    seed(
        &h,
        ws,
        true,
        vec![
            entry(WORK_ID, "行程", true),
            entry(PROJECT_ID, "專案 X", false),
        ],
    );
    let page = b.get(&tab(ws)).await;
    let url = format!("{}/calendar/{PROJECT_SEG}/rename", tab(ws));

    let resp = b
        .post(&url, &page.csrf(), &[("name", " 行銷行事曆 ")])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER);
    assert_eq!(resp.location(), tab(ws));
    // The id arrives percent-decoded.
    assert_eq!(
        fake(&h).calls(),
        [format!("calendar_rename writer {PROJECT_ID} 行銷行事曆")]
    );
    let page = b.get(&tab(ws)).await;
    assert!(has(
        &page.body,
        &tr.t1("agents-google-flash-calendar-renamed", "name", "行銷行事曆")
    ));
    assert!(page.body.contains("value=\"行銷行事曆\""));

    // Empty and too long names are rejected before the connector.
    let long = "長".repeat(201);
    for bad in ["   ", long.as_str()] {
        let resp = b.post(&url, &page.csrf(), &[("name", bad)]).await;
        assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY, "{bad:?}");
        assert!(resp.body.contains("aria-invalid=\"true\""), "{bad:?}");
        assert!(resp.body.contains("id=\"calendar-name-error-2\""));
        assert!(!resp.body.contains("id=\"calendar-name-error-1\""));
    }
    assert_eq!(fake(&h).calls().len(), 1);

    // A name another calendar has is a duplicate, shown on that row.
    let resp = b.post(&url, &page.csrf(), &[("name", "行程")]).await;
    assert_eq!(resp.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(has(&resp.body, &tr.t("agents-google-error-duplicate-name")));
    assert!(resp.body.contains("value=\"行程\""));
    assert_eq!(calendars_of(&h, ws)[1].name, "行銷行事曆");

    // A calendar that is gone is reported and not renamed.
    fake(&h).state.lock().unwrap().rename_error = Some(GoogleError::CalendarGone);
    b.post(&url, &page.csrf(), &[("name", "X")]).await;
    let page = b.get(&tab(ws)).await;
    assert!(has(&page.body, &tr.t("agents-google-flash-calendar-gone")));
}

#[tokio::test]
async fn rename_is_not_offered_while_disconnected_but_default_and_remove_are() {
    let tr = Tr::new(Lang::En);
    let (h, mut b, ws) = setup(false, true).await;
    // Recorded calendars survive a disconnect.
    seed(
        &h,
        ws,
        false,
        vec![
            entry(WORK_ID, "行程", true),
            entry(PROJECT_ID, "專案 X", false),
        ],
    );
    let page = b.get(&tab(ws)).await;
    assert!(page.body.contains("行程") && page.body.contains("專案 X"));
    assert!(!page.body.contains("/rename"), "{}", page.body);
    assert!(!page.body.contains("name=\"name\""));
    assert!(
        page.body
            .contains(&format!("action=\"{}/calendar/connect\"", tab(ws)))
    );
    for action in [
        format!("{PROJECT_SEG}/default"),
        format!("{PROJECT_SEG}/remove"),
        format!("{WORK_SEG}/remove"),
    ] {
        assert!(
            page.body
                .contains(&format!("action=\"{}/calendar/{action}\"", tab(ws))),
            "{action}"
        );
    }

    // Set default works without a connection ...
    let resp = b
        .post(
            &format!("{}/calendar/{PROJECT_SEG}/default", tab(ws)),
            &page.csrf(),
            &[],
        )
        .await;
    assert_eq!(resp.location(), tab(ws));
    let page = b.get(&tab(ws)).await;
    assert!(has(
        &page.body,
        &tr.t("agents-google-flash-calendar-default")
    ));
    let cals = calendars_of(&h, ws);
    assert!(!cals[0].is_default && cals[1].is_default);

    // ... and so does remove: the default moves to the oldest remaining.
    let resp = b
        .post(
            &format!("{}/calendar/{PROJECT_SEG}/remove", tab(ws)),
            &page.csrf(),
            &[],
        )
        .await;
    assert_eq!(resp.location(), tab(ws));
    let page = b.get(&tab(ws)).await;
    assert!(has(
        &page.body,
        &tr.t("agents-google-flash-calendar-removed")
    ));
    let cals = calendars_of(&h, ws);
    assert_eq!(cals.len(), 1);
    assert!(cals[0].is_default && cals[0].calendar_id == WORK_ID);
}

#[tokio::test]
async fn calendar_actions_need_the_csrf_token_and_known_calendars() {
    let (h, mut b, ws) = setup(false, true).await;
    seed(&h, ws, true, vec![entry(WORK_ID, "行程", true)]);
    let page = b.get(&tab(ws)).await;
    for action in ["rename", "default", "remove"] {
        let resp = b
            .post_raw(
                &format!("{}/calendar/{WORK_SEG}/{action}", tab(ws)),
                &[],
                Some(ORIGIN),
            )
            .await;
        assert_eq!(resp.status, StatusCode::BAD_REQUEST, "{action}");
        // A calendar id the agent does not have is a 404 (even for a bad name).
        let resp = b
            .post(
                &format!("{}/calendar/nope%40example.com/{action}", tab(ws)),
                &page.csrf(),
                &[("name", "   ")],
            )
            .await;
        assert_eq!(resp.status, StatusCode::NOT_FOUND, "{action}");
    }
    assert_eq!(calendars_of(&h, ws).len(), 1);
    assert!(
        fake(&h)
            .calls()
            .iter()
            .all(|c| !c.starts_with("calendar_remove writer work")),
    );
}

#[tokio::test]
async fn disconnect_keeps_the_list_and_turns_calendar_off() {
    let tr = Tr::new(Lang::En);
    let (h, mut b, ws) = setup(false, true).await;
    seed(&h, ws, true, vec![entry(WORK_ID, "行程", true)]);
    let page = b.get(&tab(ws)).await;
    b.post(
        &format!("{}/calendar/disconnect", tab(ws)),
        &page.csrf(),
        &[],
    )
    .await;
    let page = b.get(&tab(ws)).await;
    assert!(has(
        &page.body,
        &tr.t("agents-google-flash-calendar-disconnected")
    ));
    // Still listed (remove offered), rename gone.
    assert!(page.body.contains("行程"));
    assert!(page.body.contains("/remove"));
    assert!(!page.body.contains("/rename"));
}

#[tokio::test]
async fn search_finds_the_tab_only_when_shown() {
    let (_h, mut b, ws) = setup(true, false).await;
    let page = b
        .get(&format!("/console/w/{ws}/search?q=Writer+Google"))
        .await;
    assert!(
        page.body.contains(&format!("href=\"{}\"", tab(ws))),
        "{}",
        page.body
    );
    let page = b
        .get(&format!(
            "/console/w/{ws}/search?q={}",
            url::form_urlencoded::byte_serialize("雲端硬碟".as_bytes()).collect::<String>()
        ))
        .await;
    assert!(page.body.contains(&format!("href=\"{}\"", tab(ws))));

    let (_h, mut b, ws) = setup(false, false).await;
    let page = b
        .get(&format!("/console/w/{ws}/search?q=Writer+Google"))
        .await;
    assert!(!page.body.contains(&tab(ws)));
}

/// Browsers check `form-action` on every redirect of a form submission:
/// the connect forms' chain ends at Google's consent page (found in dev).
#[tokio::test]
async fn connect_forms_may_redirect_to_google() {
    let (h, mut b, ws) = setup(true, true).await;
    let page = b.get(&tab(ws)).await;
    let csp = csp_directives(&page);
    assert!(
        csp["form-action"]
            .split(' ')
            .any(|o| o == "https://accounts.google.com"),
        "{csp:?}"
    );
    // Not on the landing or login page.
    for path in ["/", "/console/login"] {
        let resp = h.browser().get(path).await;
        assert!(
            !csp_directives(&resp)["form-action"].contains("google"),
            "{path}"
        );
    }
    // Nor on a platform without Google services.
    let (_h, mut b, ws) = setup(false, false).await;
    let page = b.get(&format!("/console/w/{ws}/agents/writer")).await;
    assert!(!csp_directives(&page)["form-action"].contains("google"));
}
