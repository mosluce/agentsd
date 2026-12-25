//! Blind acceptance tests: web-console "生圖開關依可用條件呈現", "Agent 頁分頁"
//! (儲存生圖開關不影響其他開關) and "精簡的建立 Agent" (生圖關閉), from
//! openspec/changes/image-generation/specs/web-console.

mod acceptance_image_console_common;

use std::sync::{Arc, Mutex};

use acceptance_image_console_common::*;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentSpec, TenantId};
use agents_store::KeyProvider;
use agents_web::console::{
    CalendarState, DriveDisconnected, DriveListQuery, DriveState, GoogleConnectors, GoogleError,
};
use async_trait::async_trait;
use axum::http::StatusCode;

/// Google connectors: Drive available; per-agent connection set by tests.
#[derive(Default)]
struct FakeGoogle {
    connected: Mutex<Vec<String>>,
}

#[async_trait]
impl GoogleConnectors for FakeGoogle {
    fn drive_available(&self) -> bool {
        true
    }
    fn calendar_available(&self) -> bool {
        false
    }
    async fn drive_state(
        &self,
        agent: &AgentSpec,
        list: &DriveListQuery,
    ) -> Result<DriveState, GoogleError> {
        let connected = self
            .connected
            .lock()
            .unwrap()
            .contains(&agent.id.as_str().to_owned());
        Ok(DriveState {
            enabled: connected,
            connected,
            ..list.apply(vec![])
        })
    }
    async fn calendar_state(&self, _: &AgentSpec) -> Result<CalendarState, GoogleError> {
        Err(GoogleError::NotAvailable)
    }
    async fn drive_connect(&self, _: &AgentSpec, _: &str, _: &str) -> Result<String, GoogleError> {
        Err(GoogleError::NotAvailable)
    }
    async fn drive_add_files(
        &self,
        _: &AgentSpec,
        _: &str,
        _: &str,
    ) -> Result<String, GoogleError> {
        Err(GoogleError::NotAvailable)
    }
    async fn drive_remove_files(&self, _: &AgentSpec, _: &[String]) -> Result<u64, GoogleError> {
        Err(GoogleError::NotAvailable)
    }
    async fn drive_disconnect(&self, _: &AgentSpec) -> Result<DriveDisconnected, GoogleError> {
        Err(GoogleError::NotAvailable)
    }
    async fn calendar_connect(
        &self,
        _: &AgentSpec,
        _: &str,
        _: &str,
    ) -> Result<String, GoogleError> {
        Err(GoogleError::NotAvailable)
    }
    async fn calendar_rename(
        &self,
        _: &AgentSpec,
        _: &str,
        _: &str,
    ) -> Result<String, GoogleError> {
        Err(GoogleError::NotAvailable)
    }
    async fn calendar_set_default(&self, _: &AgentSpec, _: &str) -> Result<(), GoogleError> {
        Err(GoogleError::NotAvailable)
    }
    async fn calendar_remove(&self, _: &AgentSpec, _: &str) -> Result<(), GoogleError> {
        Err(GoogleError::NotAvailable)
    }
    async fn calendar_disconnect(&self, _: &AgentSpec) -> Result<bool, GoogleError> {
        Err(GoogleError::NotAvailable)
    }
}

struct World {
    h: H,
    b: B,
    ws: TenantId,
    google: Arc<FakeGoogle>,
}

async fn world(gdrive: bool, image_platform_key: bool) -> World {
    let google = Arc::new(FakeGoogle::default());
    let h = H::with_image(ImageOpts {
        gdrive,
        image_platform_key,
        google: gdrive.then(|| google.clone() as Arc<dyn GoogleConnectors>),
    })
    .await;
    let ws = h.ws("Acme", ALICE).await;
    let mut b = h.login(ALICE, "Alice").await;
    for (n, s) in [("Writer", "writer"), ("Keeper", "keeper")] {
        let r = make_agent(&mut b, ws, n, s).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    }
    World { h, b, ws, google }
}

fn url(ws: TenantId, slug: &str) -> String {
    format!("/console/w/{ws}/agents/{slug}")
}

async fn stored(w: &World, slug: &str) -> bool {
    let spec = w.h.agent(w.ws, slug).unwrap();
    w.h.store
        .tenant(w.ws)
        .image_generation_enabled(spec.key)
        .await
        .unwrap()
        .unwrap()
}

/// The image-generation checkbox tag on the tools tab (the one in the image
/// generation row; a disabled box may have no name).
fn image_checkbox(body: &str) -> String {
    let row = image_row(body);
    let at = row
        .find("type=\"checkbox\"")
        .unwrap_or_else(|| panic!("no image generation checkbox:\n{row}"));
    let start = row[..at].rfind('<').unwrap();
    let end = row[at..].find('>').unwrap() + at;
    row[start..=end].to_owned()
}

/// Text of the image generation row (from its id to the next row).
fn image_row(body: &str) -> String {
    let at = body
        .find("id=\"image_generation\"")
        .or_else(|| body.find("name=\"image_generation\""))
        .expect("image generation row");
    let rest = &body[at..];
    let end = rest
        .find("<div class=\"row\"")
        .or_else(|| rest.find("<div class=\"savebar\""))
        .or_else(|| rest.find("</form>"))
        .unwrap_or(rest.len());
    rest[..end].to_owned()
}

/// Posts the tools tab like a browser does with the current page values,
/// overriding `image_generation` (`Some("1")` = checked; `None` = only what
/// the page itself would submit when the box is unchecked or disabled).
async fn post_tools(w: &mut World, slug: &str, image: Option<&str>, network: &str) -> R {
    let u = url(w.ws, slug);
    let page = w.b.get(&format!("{u}/tools")).await;
    let csrf = page.csrf();
    let sched = if page
        .body
        .contains("name=\"schedule_tools\" value=\"1\" checked")
    {
        "1"
    } else {
        "0"
    };
    let skills = if page
        .body
        .contains("name=\"chat_skill_edits\" value=\"1\" checked")
    {
        "1"
    } else {
        "0"
    };
    let mut f: Vec<(&str, &str)> = vec![
        ("section", "tools"),
        ("network", network),
        ("schedule_tools", "0"),
        ("chat_skill_edits", "0"),
    ];
    if sched == "1" {
        f.push(("schedule_tools", "1"));
    }
    if skills == "1" {
        f.push(("chat_skill_edits", "1"));
    }
    // The hidden "0" a browser submits (unless the page disables it too).
    let hidden = "type=\"hidden\" name=\"image_generation\" value=\"0\"";
    if let Some(at) = page.body.find(hidden) {
        let end = page.body[at..].find('>').unwrap() + at;
        if !page.body[at..end].contains("disabled") {
            f.push(("image_generation", "0"));
        }
    }
    if let Some(v) = image {
        f.push(("image_generation", v));
    }
    w.b.post(&u, &csrf, &f).await
}

// ------------------------------------------------------------------ tests

/// Scenario 以最少欄位建立 (生圖關閉).
#[tokio::test]
async fn new_agent_has_image_generation_off() {
    let w = world(true, true).await;
    assert!(!stored(&w, "writer").await);
    let mut w = w;
    let p = w.b.get(&format!("{}/tools", url(w.ws, "writer"))).await;
    assert_eq!(p.status, StatusCode::OK);
    assert!(!image_checkbox(&p.body).contains("checked"));
}

/// The tools tab explains Drive and the monthly quota.
#[tokio::test]
async fn tools_tab_explains_drive_and_quota() {
    let mut w = world(true, true).await;
    let p = w.b.get(&format!("{}/tools", url(w.ws, "writer"))).await;
    let row = image_row(&p.body);
    assert!(row.contains("Drive"), "{row}");
    assert!(row.to_lowercase().contains("quota"), "{row}");
    assert!(!image_checkbox(&p.body).contains("disabled"));
}

/// Scenario 儲存生圖開關不影響其他開關.
#[tokio::test]
async fn saving_image_toggle_keeps_other_settings() {
    let mut w = world(true, true).await;
    let before = w.h.agent(w.ws, "writer").unwrap();
    let t = w.h.store.tenant(w.ws);
    let sched_before = t.schedule_tools_enabled(before.key).await.unwrap();
    let skills_before = t.chat_skill_edits_enabled(before.key).await.unwrap();
    let r = post_tools(&mut w, "writer", Some("1"), "none").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(
        r.location().ends_with("/agents/writer/tools") || r.location().contains("/tools"),
        "{}",
        r.location()
    );
    assert!(stored(&w, "writer").await);
    assert!(!stored(&w, "keeper").await, "other agents unaffected");
    let after = w.h.agent(w.ws, "writer").unwrap();
    assert_eq!(after.network, before.network);
    assert_eq!(after.name, before.name);
    assert_eq!(after.model, before.model);
    assert_eq!(after.effort, before.effort);
    assert_eq!(after.instructions, before.instructions);
    let t = w.h.store.tenant(w.ws);
    assert_eq!(
        t.schedule_tools_enabled(after.key).await.unwrap(),
        sched_before
    );
    assert_eq!(
        t.chat_skill_edits_enabled(after.key).await.unwrap(),
        skills_before
    );
    let p = w.b.get(&format!("{}/tools", url(w.ws, "writer"))).await;
    assert!(image_checkbox(&p.body).contains("checked"));
    // And turning it off again.
    let r = post_tools(&mut w, "writer", None, "none").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(!stored(&w, "writer").await);
}

/// Saving another field of the tools tab does not change the image toggle.
#[tokio::test]
async fn saving_network_keeps_image_toggle() {
    let mut w = world(true, true).await;
    assert_eq!(
        post_tools(&mut w, "writer", Some("1"), "none").await.status,
        StatusCode::SEE_OTHER
    );
    let r = post_tools(&mut w, "writer", Some("1"), "egress").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(stored(&w, "writer").await);
    assert_eq!(
        w.h.agent(w.ws, "writer").unwrap().network,
        NetworkMode::Egress
    );
}

/// Scenario 沒有可用的生圖憑證.
#[tokio::test]
async fn no_credential_shows_disabled_toggle_with_openai_key_hint() {
    let mut w = world(true, false).await;
    let p = w.b.get(&format!("{}/tools", url(w.ws, "writer"))).await;
    assert_eq!(p.status, StatusCode::OK);
    assert!(
        image_checkbox(&p.body).contains("disabled"),
        "{}",
        image_checkbox(&p.body)
    );
    let row = image_row(&p.body);
    assert!(
        row.contains("OpenAI"),
        "hints at registering an OpenAI key: {row}"
    );
}

/// Scenario 強制送出開啟 (no credential).
#[tokio::test]
async fn forced_enable_without_credential_is_422_and_unchanged() {
    let mut w = world(true, false).await;
    let r = post_tools(&mut w, "writer", Some("1"), "none").await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    assert!(
        r.body.contains("name=\"section\" value=\"tools\""),
        "shows the tools tab"
    );
    assert!(!stored(&w, "writer").await);
}

/// Platform without Google Drive: disabled, and forced enable rejected.
#[tokio::test]
async fn platform_without_drive_disables_toggle() {
    let mut w = world(false, true).await;
    w.h.add_key(w.ws, KeyProvider::OpenAi, false).await;
    let p = w.b.get(&format!("{}/tools", url(w.ws, "writer"))).await;
    assert_eq!(p.status, StatusCode::OK);
    assert!(
        image_checkbox(&p.body).contains("disabled"),
        "{}",
        image_checkbox(&p.body)
    );
    let r = post_tools(&mut w, "writer", Some("1"), "none").await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    assert!(!stored(&w, "writer").await);
}

/// A tenant OpenAI key alone makes the toggle available.
#[tokio::test]
async fn tenant_openai_key_enables_toggle() {
    let mut w = world(true, false).await;
    w.h.add_key(w.ws, KeyProvider::OpenAi, false).await;
    let p = w.b.get(&format!("{}/tools", url(w.ws, "writer"))).await;
    assert!(!image_checkbox(&p.body).contains("disabled"));
    let r = post_tools(&mut w, "writer", Some("1"), "none").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(stored(&w, "writer").await);
}

/// Scenario 開啟但尚未連接 Drive.
#[tokio::test]
async fn enabled_without_drive_connection_links_to_google_tab() {
    let mut w = world(true, true).await;
    assert_eq!(
        post_tools(&mut w, "writer", Some("1"), "none").await.status,
        StatusCode::SEE_OTHER
    );
    let u = url(w.ws, "writer");
    let p = w.b.get(&format!("{u}/tools")).await;
    let row = image_row(&p.body);
    assert!(
        row.contains(&format!("{u}/google")),
        "links to the Google services tab: {row}"
    );
    // Once connected, the hint goes away.
    w.google.connected.lock().unwrap().push("writer".to_owned());
    let p = w.b.get(&format!("{u}/tools")).await;
    let row = image_row(&p.body);
    assert!(!row.contains(&format!("{u}/google")), "{row}");
}

/// Scenario 移除 OpenAI Key 後.
#[tokio::test]
async fn removing_and_re_adding_openai_key_keeps_stored_toggle() {
    let mut w = world(true, false).await;
    w.h.add_key(w.ws, KeyProvider::OpenAi, false).await;
    assert_eq!(
        post_tools(&mut w, "writer", Some("1"), "none").await.status,
        StatusCode::SEE_OTHER
    );
    assert!(stored(&w, "writer").await);
    assert!(
        w.h.store
            .tenant(w.ws)
            .remove_model_key(KeyProvider::OpenAi)
            .await
            .unwrap()
    );
    let u = url(w.ws, "writer");
    let p = w.b.get(&format!("{u}/tools")).await;
    assert!(
        image_checkbox(&p.body).contains("disabled"),
        "{}",
        image_checkbox(&p.body)
    );
    assert!(image_row(&p.body).contains("OpenAI"));
    assert!(stored(&w, "writer").await, "stored value stays on");

    // Saving the tools tab (e.g. the network) as a browser would must not
    // wipe the stored value.
    let r = post_tools(&mut w, "writer", None, "egress").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(
        stored(&w, "writer").await,
        "saving other tools-tab fields while the toggle is disabled turned it off"
    );

    w.h.add_key(w.ws, KeyProvider::OpenAi, false).await;
    let p = w.b.get(&format!("{u}/tools")).await;
    let cb = image_checkbox(&p.body);
    assert!(!cb.contains("disabled"), "{cb}");
    assert!(cb.contains("checked"), "back on: {cb}");
}

/// Scenario 其他租戶的 Agent 分頁 (with the image field).
#[tokio::test]
async fn other_tenants_agent_is_404() {
    let mut w = world(true, true).await;
    let other = w.h.ws("Other", BOB).await;
    let mut bob = w.h.login(BOB, "Bob").await;
    let r = make_agent(&mut bob, other, "Theirs", "theirs").await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    // Alice posts to Bob's agent under her own workspace id and his.
    let csrf =
        w.b.get(&format!("{}/tools", url(w.ws, "writer")))
            .await
            .csrf();
    for path in [url(w.ws, "theirs"), url(other, "theirs")] {
        let r =
            w.b.post(
                &path,
                &csrf,
                &[
                    ("section", "tools"),
                    ("network", "none"),
                    ("image_generation", "1"),
                ],
            )
            .await;
        assert!(
            r.status == StatusCode::NOT_FOUND || r.status == StatusCode::FORBIDDEN,
            "{path}: {}",
            r.status
        );
    }
    let spec = w.h.agent(other, "theirs").unwrap();
    assert_eq!(
        w.h.store
            .tenant(other)
            .image_generation_enabled(spec.key)
            .await
            .unwrap(),
        Some(false)
    );
    let _ = &mut w;
}
