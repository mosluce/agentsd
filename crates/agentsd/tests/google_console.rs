//! connectors-to-console 4.1: the console's Google services backend over the
//! real store, directory and connector services (no Google request is made
//! by these operations).

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::sync::Arc;
use std::time::Duration;

use agents_connector_gcal::{Gcal, GcalSettings};
use agents_connector_gdrive::{Gdrive, GdriveSettings, GoogleEndpoints};
use agents_core::testing::{TEST_TENANT_ID, agent_spec};
use agents_core::{AgentId, AgentSpec, TenantId};
use agents_store::{AgentDefinition, DriveFileSource, MasterKey, SecretString, Store};
use agents_tenancy::{AgentDirectory, DirectoryConfig};
use agents_web::LinkPayload;
use agents_web::console::{DriveKindFilter, DriveListQuery, GoogleConnectors, GoogleError};
use agentsd::google_console::ConsoleGoogle;

const LINK_KEY: &str = "SECRET-link";
const BACK: &str = "/console/w/t/agents/a/google";

fn id(s: &str) -> AgentId {
    AgentId::new(s).unwrap()
}

fn endpoints() -> GoogleEndpoints {
    GoogleEndpoints::under(&url::Url::parse("http://127.0.0.1:9/").unwrap())
}

fn gdrive(store: Store) -> Gdrive {
    Gdrive::new(
        GdriveSettings {
            public_url: url::Url::parse("https://agents.example.com").unwrap(),
            client_id: "cid".into(),
            client_secret: SecretString::new("SECRET-client"),
            api_key: "key".into(),
            project_number: "1".into(),
            link_signing_key: SecretString::new(LINK_KEY),
            master_key: MasterKey::from_bytes(&[7u8; 32]).unwrap(),
            endpoints: endpoints(),
            link_ttl: GdriveSettings::DEFAULT_LINK_TTL,
            max_file_bytes: GdriveSettings::DEFAULT_MAX_FILE_BYTES,
            max_read_chars: GdriveSettings::DEFAULT_MAX_READ_CHARS,
            http_timeout: Duration::from_secs(2),
        },
        store,
    )
    .unwrap()
}

fn gcal(store: Store) -> Gcal {
    Gcal::new(
        GcalSettings {
            public_url: url::Url::parse("https://agents.example.com").unwrap(),
            client_id: "cid".into(),
            client_secret: SecretString::new("SECRET-client"),
            link_signing_key: SecretString::new(LINK_KEY),
            master_key: MasterKey::from_bytes(&[7u8; 32]).unwrap(),
            endpoints: agents_connector_gcal::GoogleEndpoints::under(
                &url::Url::parse("http://127.0.0.1:9/").unwrap(),
            ),
            link_ttl: GcalSettings::DEFAULT_LINK_TTL,
            default_time_zone: "Asia/Taipei".into(),
            http_timeout: Duration::from_secs(2),
        },
        store,
    )
    .unwrap()
}

fn def(slug: &str, connectors: &[&str], disabled: bool) -> AgentDefinition {
    let b = agent_spec(slug);
    AgentDefinition {
        slug: id(slug),
        name: format!("Agent {slug}"),
        model: b.model,
        effort: b.effort,
        network: b.network,
        instructions: "keep me".into(),
        connectors: connectors.iter().map(|s| (*s).to_owned()).collect(),
        resources: None,
        disabled,
    }
}

struct Rig {
    store: Store,
    dir: Arc<AgentDirectory>,
    google: ConsoleGoogle,
    _data: tempfile::TempDir,
}

impl Rig {
    async fn new(defs: Vec<AgentDefinition>, drive: bool, calendar: bool) -> Self {
        let store = Store::open_in_memory().await.unwrap();
        agents_store::testing::register_test_agents(&store, &[agent_spec("seed")])
            .await
            .unwrap();
        let data = tempfile::tempdir().unwrap();
        let dir = Arc::new(
            AgentDirectory::load(
                store.clone(),
                DirectoryConfig {
                    data_dir: data.path().to_owned(),
                    default_resources: Default::default(),
                },
            )
            .await
            .unwrap(),
        );
        for d in defs {
            dir.create(TEST_TENANT_ID, d).await.unwrap();
        }
        let google = ConsoleGoogle::new(
            drive.then(|| gdrive(store.clone()).service()),
            calendar.then(|| gcal(store.clone()).service()),
            dir.clone(),
        );
        Self {
            store,
            dir,
            google,
            _data: data,
        }
    }

    fn spec(&self, slug: &str) -> AgentSpec {
        self.dir.by_slug(TEST_TENANT_ID, &id(slug)).unwrap()
    }

    async fn definition(&self, slug: &str) -> AgentDefinition {
        self.store
            .tenant(TEST_TENANT_ID)
            .agent_record_by_slug(&id(slug))
            .await
            .unwrap()
            .unwrap()
            .definition
    }
}

/// The signed payload of a link the backend returned.
fn payload(url: &str) -> LinkPayload {
    let u = url::Url::parse(url).unwrap();
    let t = u
        .query_pairs()
        .find(|(k, _)| k == "t")
        .unwrap()
        .1
        .into_owned();
    agents_web::signed_link::verify(&t, LINK_KEY.as_bytes(), std::time::SystemTime::now()).unwrap()
}

#[tokio::test]
async fn availability_follows_the_services() {
    let r = Rig::new(vec![], true, false).await;
    assert!(r.google.drive_available());
    assert!(!r.google.calendar_available());
    let a = agent_spec("x");
    assert_eq!(
        r.google.calendar_state(&a).await,
        Err(GoogleError::NotAvailable)
    );
    assert_eq!(
        r.google.calendar_connect(&a, "u", BACK).await,
        Err(GoogleError::NotAvailable)
    );
}

#[tokio::test]
async fn connect_enables_the_connector_and_keeps_the_rest() {
    let r = Rig::new(vec![def("a", &["x"], true)], true, true).await;
    let before = r.definition("a").await;

    let url = r
        .google
        .drive_connect(&r.spec("a"), "member-1", BACK)
        .await
        .unwrap();
    assert!(
        url.starts_with("https://agents.example.com/drive/connect?t="),
        "{url}"
    );
    let p = payload(&url);
    assert_eq!(p.return_to.as_deref(), Some(BACK));
    assert_eq!(p.discord_user_id, "member-1");
    assert_eq!(p.agent_key, r.spec("a").key);

    let url = r
        .google
        .calendar_connect(&r.spec("a"), "member-1", BACK)
        .await
        .unwrap();
    assert!(
        url.starts_with("https://agents.example.com/calendar/connect?t="),
        "{url}"
    );
    // The link carries no calendar name any more (gcal-multi-calendar D2).
    let p = payload(&url);
    assert_eq!(p.return_to.as_deref(), Some(BACK));
    assert_eq!(p.agent_key, r.spec("a").key);
    assert!(
        r.google
            .calendar_state(&r.spec("a"))
            .await
            .unwrap()
            .calendars
            .is_empty()
    );

    let after = r.definition("a").await;
    let mut expected = before;
    expected
        .connectors
        .extend(["gdrive".to_owned(), "gcal".to_owned()]);
    assert_eq!(
        after, expected,
        "only the connectors changed; still disabled"
    );
    let spec = r.spec("a");
    assert!(spec.has_connector("gdrive") && spec.has_connector("gcal") && spec.disabled);
}

const WORK: &str = "work@group.calendar.google.com";
const PROJ: &str = "proj@group.calendar.google.com";

#[tokio::test]
async fn calendar_state_lists_recorded_calendars_and_survives_disconnect() {
    let r = Rig::new(
        vec![def("a", &["gcal"], false), def("b", &["gcal"], false)],
        false,
        true,
    )
    .await;
    let ts = r.store.tenant(TEST_TENANT_ID);
    let a = ts.agent(r.spec("a").key).await.unwrap();
    let b = ts.agent(r.spec("b").key).await.unwrap();
    a.insert_agent_calendar(WORK, "行程").await.unwrap();
    a.insert_agent_calendar(PROJ, "專案 X").await.unwrap();
    b.insert_agent_calendar("other@group.calendar.google.com", "Other")
        .await
        .unwrap();

    let state = r.google.calendar_state(&r.spec("a")).await.unwrap();
    assert!(state.enabled && !state.connected);
    let cals: Vec<(&str, &str, bool)> = state
        .calendars
        .iter()
        .map(|c| (c.calendar_id.as_str(), c.name.as_str(), c.is_default))
        .collect();
    assert_eq!(cals, [(WORK, "行程", true), (PROJ, "專案 X", false)]);

    // Disconnecting turns the connector off but keeps the calendars.
    r.google.calendar_disconnect(&r.spec("a")).await.unwrap();
    let state = r.google.calendar_state(&r.spec("a")).await.unwrap();
    assert!(!state.enabled && state.calendars.len() == 2);
}

#[tokio::test]
async fn set_default_and_remove_are_per_agent_and_work_while_disconnected() {
    let r = Rig::new(
        vec![def("a", &["gcal"], false), def("b", &["gcal"], false)],
        false,
        true,
    )
    .await;
    let ts = r.store.tenant(TEST_TENANT_ID);
    let a = ts.agent(r.spec("a").key).await.unwrap();
    let b = ts.agent(r.spec("b").key).await.unwrap();
    a.insert_agent_calendar(WORK, "行程").await.unwrap();
    a.insert_agent_calendar(PROJ, "專案 X").await.unwrap();
    b.insert_agent_calendar(PROJ, "B 的專案").await.unwrap();

    // No credential is stored: only the store changes.
    r.google
        .calendar_set_default(&r.spec("a"), PROJ)
        .await
        .unwrap();
    assert_eq!(
        a.default_calendar().await.unwrap().unwrap().calendar_id,
        PROJ
    );

    // Another agent's calendar id, or an unknown one, is "not found" and
    // changes nothing.
    assert_eq!(
        r.google.calendar_set_default(&r.spec("a"), "nope@x").await,
        Err(GoogleError::CalendarNotFound)
    );
    assert_eq!(
        r.google.calendar_remove(&r.spec("a"), "nope@x").await,
        Err(GoogleError::CalendarNotFound)
    );

    // Removing the default promotes the oldest remaining one; b is untouched.
    r.google.calendar_remove(&r.spec("a"), PROJ).await.unwrap();
    let left = a.agent_calendars().await.unwrap();
    assert_eq!(left.len(), 1);
    assert!(left[0].calendar_id == WORK && left[0].is_default);
    assert_eq!(b.agent_calendars().await.unwrap().len(), 1);
    assert_eq!(
        r.google.calendar_remove(&r.spec("a"), PROJ).await,
        Err(GoogleError::CalendarNotFound),
        "already removed"
    );
}

#[tokio::test]
async fn rename_checks_the_calendar_name_and_connection_before_google() {
    let r = Rig::new(vec![def("a", &["gcal"], false)], false, true).await;
    let ts = r.store.tenant(TEST_TENANT_ID);
    let a = ts.agent(r.spec("a").key).await.unwrap();
    a.insert_agent_calendar(WORK, "行程").await.unwrap();
    a.insert_agent_calendar(PROJ, "專案 X").await.unwrap();
    let long = "x".repeat(agents_connector_gcal::MAX_CALENDAR_NAME_CHARS + 1);
    for bad in ["", "   ", "a\u{7}b", long.as_str()] {
        assert_eq!(
            r.google.calendar_rename(&r.spec("a"), PROJ, bad).await,
            Err(GoogleError::InvalidName),
            "{bad:?}"
        );
    }
    assert_eq!(
        r.google.calendar_rename(&r.spec("a"), PROJ, "行程").await,
        Err(GoogleError::DuplicateName)
    );
    assert_eq!(
        r.google.calendar_rename(&r.spec("a"), "nope@x", "Y").await,
        Err(GoogleError::CalendarNotFound)
    );
    // Valid, but not connected.
    assert_eq!(
        r.google.calendar_rename(&r.spec("a"), PROJ, "新名").await,
        Err(GoogleError::NotConnected)
    );
}

#[tokio::test]
async fn disconnect_turns_the_connector_off() {
    let r = Rig::new(vec![def("a", &["gdrive", "gcal", "x"], false)], true, true).await;
    let done = r.google.drive_disconnect(&r.spec("a")).await.unwrap();
    assert!(!done.had_credential);
    assert!(!r.spec("a").has_connector("gdrive"));
    assert!(r.spec("a").has_connector("gcal"), "Calendar untouched");

    let had = r.google.calendar_disconnect(&r.spec("a")).await.unwrap();
    assert!(!had);
    let spec = r.spec("a");
    assert!(!spec.has_connector("gcal") && spec.has_connector("x") && !spec.disabled);
}

#[tokio::test]
async fn add_files_needs_a_connection() {
    let r = Rig::new(vec![def("a", &["gdrive"], false)], true, false).await;
    assert_eq!(
        r.google.drive_add_files(&r.spec("a"), "u", BACK).await,
        Err(GoogleError::NotConnected)
    );
    let ts = r.store.tenant(TEST_TENANT_ID);
    let st = ts.agent(r.spec("a").key).await.unwrap();
    st.save_drive_credential(
        &MasterKey::from_bytes(&[7u8; 32]).unwrap(),
        &SecretString::new("refresh"),
        &["https://www.googleapis.com/auth/drive.file".to_owned()],
    )
    .await
    .unwrap();
    let url = r
        .google
        .drive_add_files(&r.spec("a"), "u", BACK)
        .await
        .unwrap();
    assert!(
        url.starts_with("https://agents.example.com/drive/picker?t="),
        "{url}"
    );
    assert_eq!(payload(&url).return_to.as_deref(), Some(BACK));
}

#[tokio::test]
async fn state_lists_files_and_removal_is_per_agent() {
    let r = Rig::new(
        vec![def("a", &["gdrive"], false), def("b", &["gdrive"], false)],
        true,
        false,
    )
    .await;
    let ts = r.store.tenant(TEST_TENANT_ID);
    let a = ts.agent(r.spec("a").key).await.unwrap();
    let b = ts.agent(r.spec("b").key).await.unwrap();
    a.add_drive_file("f1", "Doc", "text/plain", DriveFileSource::Picked)
        .await
        .unwrap();
    a.add_drive_file("f2", "Made", "text/plain", DriveFileSource::Created)
        .await
        .unwrap();
    b.add_drive_file("f1", "Doc", "text/plain", DriveFileSource::Picked)
        .await
        .unwrap();

    let state = r
        .google
        .drive_state(&r.spec("a"), &DriveListQuery::default())
        .await
        .unwrap();
    assert!(state.enabled && !state.connected);
    assert_eq!(
        (state.total, state.matched, state.page, state.pages),
        (2, 2, 1, 1)
    );
    let files: Vec<(&str, bool)> = state
        .files
        .iter()
        .map(|f| (f.id.as_str(), f.created_by_agent))
        .collect();
    // Newest first (console-drive-list-paging): f2 was added last.
    assert_eq!(files, [("f2", true), ("f1", false)]);
    let folders = DriveListQuery {
        kind: DriveKindFilter::Folder,
        ..DriveListQuery::default()
    };
    let state = r.google.drive_state(&r.spec("a"), &folders).await.unwrap();
    assert_eq!((state.total, state.matched), (2, 0));

    let removed = r
        .google
        .drive_remove_files(&r.spec("a"), &["f1".into(), "zzz".into()])
        .await
        .unwrap();
    assert_eq!(removed, 1);
    assert!(!a.contains_drive_file("f1").await.unwrap());
    assert!(
        b.contains_drive_file("f1").await.unwrap(),
        "b keeps its file"
    );

    // An agent spec of another tenant (same key) reaches nothing here.
    let mut foreign = r.spec("a");
    foreign.tenant_id = TenantId::random();
    assert!(
        r.google
            .drive_state(&foreign, &DriveListQuery::default())
            .await
            .unwrap()
            .files
            .is_empty()
    );
}
