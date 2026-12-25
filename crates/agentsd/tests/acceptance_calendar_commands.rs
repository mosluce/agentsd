//! Acceptance for google-calendar-connector tasks 5.1 and 5.2: the platform
//! switch (`[google] calendar = true`) wires the Calendar routes and tools.
//! The `/calendar` Discord commands were removed (connectors-to-console).

mod acc3;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::sync::Arc;

use acc3::*;
use agents_agent_loop::testing::text_response;
use agents_core::config::{Config, Secrets};
use agents_core::tool::{Tool, ToolContext, ToolFatal, ToolOutput};
use agents_store::Store;
use agents_web::WebServer;
use agentsd::app::GoogleConnectors;
use serde_json::{Value, json};

// ------------------------------------------------ routes (task 5.1)

const GOOGLE_BASE: &str =
    "[google]\nclient_id = \"cid\"\napi_key = \"browser-key\"\nproject_number = \"1\"\n";

fn secrets() -> Secrets {
    Secrets {
        discord_client_secret: None,
        google_client_secret: Some(SECRET_GOOGLE.into()),
        master_key: MASTER_KEY.into(),
        link_signing_key: SECRET_LINK.into(),
    }
}

async fn connectors(extra: &str) -> (GoogleConnectors, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agents.toml");
    std::fs::write(
        &path,
        config_text(dir.path(), "run_timeout_secs = 30", extra, ""),
    )
    .unwrap();
    let config = Config::load(&path).unwrap();
    let store = Store::open_in_memory().await.unwrap();
    let c = GoogleConnectors::from_config(&config, &secrets(), &store).unwrap();
    (c, dir)
}

/// Status of `GET path` on a server with the connectors' public routes.
async fn status(c: &GoogleConnectors, path: &str) -> reqwest::StatusCode {
    let server = WebServer::bind(
        "127.0.0.1:0",
        c.public_router(),
        agents_web::WebSettings::default(),
    )
    .await
    .unwrap();
    let addr = server.public_addr().unwrap();
    let (stop, rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(server.run(async {
        let _ = rx.await;
    }));
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let s = client
        .get(format!("http://{addr}{path}"))
        .send()
        .await
        .unwrap()
        .status();
    let _ = stop.send(());
    let _ = task.await;
    s
}

#[tokio::test]
async fn calendar_routes_are_mounted_only_with_calendar_true() {
    let (none, _d1) = connectors("").await;
    assert!(none.gdrive.is_none() && none.gcal.is_none());
    assert_eq!(
        status(&none, "/calendar/connect").await,
        reqwest::StatusCode::NOT_FOUND
    );

    let (off, _d2) = connectors(GOOGLE_BASE).await;
    assert!(off.gdrive.is_some(), "Drive needs only [google]");
    assert!(off.gcal.is_none(), "calendar defaults to false");
    assert_eq!(
        status(&off, "/calendar/connect").await,
        reqwest::StatusCode::NOT_FOUND
    );
    assert_eq!(
        status(&off, "/calendar/callback").await,
        reqwest::StatusCode::NOT_FOUND
    );
    assert_ne!(
        status(&off, "/drive/connect").await,
        reqwest::StatusCode::NOT_FOUND
    );

    let (explicit_off, _d3) = connectors(&format!("{GOOGLE_BASE}calendar = false\n")).await;
    assert!(explicit_off.gcal.is_none());
    assert_eq!(
        status(&explicit_off, "/calendar/connect").await,
        reqwest::StatusCode::NOT_FOUND
    );

    let (on, _d4) = connectors(&format!("{GOOGLE_BASE}calendar = true\n")).await;
    assert!(on.gdrive.is_some() && on.gcal.is_some());
    assert_ne!(
        status(&on, "/calendar/connect").await,
        reqwest::StatusCode::NOT_FOUND
    );
    assert_ne!(
        status(&on, "/drive/connect").await,
        reqwest::StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn an_invalid_calendar_time_zone_fails_startup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agents.toml");
    std::fs::write(
        &path,
        config_text(
            dir.path(),
            "run_timeout_secs = 30",
            &format!("{GOOGLE_BASE}calendar = true\ncalendar_time_zone = \"Mars/Olympus\"\n"),
            "",
        ),
    )
    .unwrap();
    // Rejected either when the configuration loads or when the connector
    // is built; never silently ignored.
    if let Ok(config) = Config::load(&path) {
        let store = Store::open_in_memory().await.unwrap();
        assert!(GoogleConnectors::from_config(&config, &secrets(), &store).is_err());
    }
}

// ------------------------------------------------ tool gating (task 5.1)

struct NamedTool(&'static str);
#[async_trait::async_trait]
impl Tool for NamedTool {
    fn name(&self) -> &str {
        self.0
    }
    fn definition(&self) -> Value {
        json!({"name": self.0, "description": "x", "input_schema": {"type": "object"}})
    }
    async fn call(&self, _c: &ToolContext<'_>, _i: Value) -> Result<ToolOutput, ToolFatal> {
        unreachable!("never called")
    }
}

fn gcal_tools() -> Option<Vec<Arc<dyn Tool>>> {
    Some(vec![
        Arc::new(NamedTool("gcal_list_events")),
        Arc::new(NamedTool("gcal_create_event")),
    ])
}

fn gdrive_tools() -> Option<Vec<Arc<dyn Tool>>> {
    Some(vec![Arc::new(NamedTool("gdrive_list_files"))])
}

async fn tools_of(p: &Plat, channel: &str) -> Vec<String> {
    let n = p.requests().len();
    p.fake.push_response(text_response("ok"));
    p.say(channel, &format!("t-{channel}"), "hi").await;
    tool_names(&p.requests()[n])
}

#[tokio::test]
async fn gcal_tools_only_for_agents_with_the_gcal_connector() {
    let p = Plat::with(Opts {
        agents: format!(
            "{}{}{}{}",
            agent("plain", ""),
            agent("cal", "connectors = [\"gcal\"]"),
            agent("drv", "connectors = [\"gdrive\"]"),
            agent("both", "connectors = [\"gdrive\", \"gcal\"]"),
        ),
        gdrive_tools: gdrive_tools(),
        gcal_tools: gcal_tools(),
        github_tools: None,
        ..Opts::default()
    })
    .await;
    for a in ["plain", "cal", "drv", "both"] {
        p.bind(&format!("c-{a}"), a).await;
    }
    let plain = tools_of(&p, "c-plain").await;
    let cal = tools_of(&p, "c-cal").await;
    let drv = tools_of(&p, "c-drv").await;
    let both = tools_of(&p, "c-both").await;

    let gcal = |t: &[String]| t.iter().filter(|n| n.starts_with("gcal_")).count();
    let gdrive = |t: &[String]| t.iter().filter(|n| n.starts_with("gdrive_")).count();
    assert_eq!((gcal(&plain), gdrive(&plain)), (0, 0), "{plain:?}");
    assert_eq!((gcal(&cal), gdrive(&cal)), (2, 0), "{cal:?}");
    assert_eq!((gcal(&drv), gdrive(&drv)), (0, 1), "{drv:?}");
    assert_eq!((gcal(&both), gdrive(&both)), (2, 1), "{both:?}");
    // Sandbox tools are unchanged by the connectors.
    let rest = |t: &[String]| {
        t.iter()
            .filter(|n| !n.starts_with("gcal_") && !n.starts_with("gdrive_"))
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(rest(&plain), rest(&both));
}

#[tokio::test]
async fn no_gcal_tools_when_the_platform_has_no_calendar() {
    let p = Plat::with(Opts {
        agents: format!(
            "{}{}",
            agent("cal", "connectors = [\"gcal\"]"),
            agent("drv", "connectors = [\"gdrive\"]"),
        ),
        gdrive_tools: gdrive_tools(),
        ..Opts::default()
    })
    .await;
    p.bind("c-cal", "cal").await;
    p.bind("c-drv", "drv").await;
    let cal = tools_of(&p, "c-cal").await;
    let drv = tools_of(&p, "c-drv").await;
    assert!(!cal.iter().any(|n| n.starts_with("gcal_")), "{cal:?}");
    assert!(!cal.iter().any(|n| n.starts_with("gdrive_")), "{cal:?}");
    assert!(drv.iter().any(|n| n == "gdrive_list_files"), "{drv:?}");
}

#[tokio::test]
async fn calendar_hint_follows_the_wired_calendar_tools() {
    const HINT: &str = "connect Google Calendar there";
    let sys = |p: &Plat, i: usize| serde_json::to_string(&p.requests()[i].system).unwrap();

    let p = Plat::with(Opts {
        agents: format!(
            "{}{}",
            agent("plain", ""),
            agent("cal", "connectors = [\"gcal\"]")
        ),
        gcal_tools: gcal_tools(),
        github_tools: None,
        ..Opts::default()
    })
    .await;
    p.bind("c-plain", "plain").await;
    p.bind("c-cal", "cal").await;
    tools_of(&p, "c-plain").await;
    tools_of(&p, "c-cal").await;
    assert!(sys(&p, 0).contains(HINT), "platform on, agent without gcal");
    assert!(!sys(&p, 1).contains(HINT), "agent already has gcal");

    let p = Plat::with(Opts {
        agents: agent("plain", ""),
        ..Opts::default()
    })
    .await;
    p.bind("c-plain", "plain").await;
    tools_of(&p, "c-plain").await;
    assert!(!sys(&p, 0).contains(HINT), "platform off");
}
