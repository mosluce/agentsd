//! connectors-to-console 2.3–2.4 and gcal-multi-calendar 2.1: connecting
//! from the console (return path, no calendar created), the calendar list,
//! and renaming / setting the default / removing calendars.

mod common;

use agents_connector_gcal::{CalendarError, CalendarInfo, CalendarStatus};
use axum::http::{StatusCode, header};
use common::*;
use url::Url;

const BACK: &str = "/console/w/t/agents/agent-a/google";

/// Run the console connect flow for `id` and answer Google with `code`
/// (`None`: the user cancels). Returns the callback response.
async fn console_connect(h: &Harness, id: &str, code: Option<&str>) -> axum::response::Response {
    let link = h
        .gcal
        .service()
        .console_connect_link(&spec(id), "discord-user-1", BACK)
        .await
        .unwrap();
    let resp = h.get(link.as_str(), None).await;
    assert!(resp.status().is_redirection(), "{}", resp.status());
    let authorize = Url::parse(location(&resp)).unwrap();
    let cookie = resp.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let state = query(&authorize, "state").unwrap();
    let cb = match code {
        Some(code) => Harness::callback_url(&state, code).to_string(),
        None => format!("/calendar/callback?state={state}&error=access_denied"),
    };
    h.get(&cb, Some(&cookie)).await
}

fn info(calendar_id: &str, name: &str, is_default: bool) -> CalendarInfo {
    CalendarInfo {
        calendar_id: calendar_id.into(),
        name: name.into(),
        is_default,
    }
}

#[tokio::test]
async fn connecting_returns_to_the_console_without_creating_a_calendar() {
    let h = Harness::start().await;
    let resp = console_connect(&h, "agent-a", Some("c1")).await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&resp), format!("{BACK}?google=calendar-connected"));
    assert!(h.mock.calendar_requests().is_empty());
    assert_eq!(
        h.gcal.service().status(&spec("agent-a")).await.unwrap(),
        CalendarStatus {
            connected: true,
            calendars: vec![]
        }
    );
}

#[tokio::test]
async fn the_signed_link_returns_to_the_console() {
    let h = Harness::start().await;
    let link = h
        .gcal
        .service()
        .console_connect_link(&spec("agent-a"), "u", BACK)
        .await
        .unwrap();
    let t = query(&link, "t").unwrap();
    let payload =
        agents_web::signed_link::verify(&t, LINK_KEY.as_bytes(), std::time::SystemTime::now())
            .unwrap();
    assert_eq!(payload.return_to.as_deref(), Some(BACK));
}

#[tokio::test]
async fn cancel_returns_to_the_console() {
    let h = Harness::start().await;
    let resp = console_connect(&h, "agent-a", None).await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&resp), format!("{BACK}?google=calendar-cancelled"));
    assert!(h.mock.calendar_requests().is_empty());
}

#[tokio::test]
async fn status_lists_calendars_oldest_first_without_google() {
    let h = Harness::start().await;
    console_connect(&h, "agent-a", Some("c1")).await;
    let a = h.record_calendar("agent-a", "行程").await;
    let b = h.record_calendar("agent-a", "專案 X").await;
    h.mock.clear_requests();
    assert_eq!(
        h.gcal.service().status(&spec("agent-a")).await.unwrap(),
        CalendarStatus {
            connected: true,
            calendars: vec![info(&a, "行程", true), info(&b, "專案 X", false)]
        }
    );
    assert!(h.mock.requests().is_empty());
}

#[tokio::test]
async fn rename_updates_google_and_the_record() {
    let h = Harness::start().await;
    console_connect(&h, "agent-a", Some("c1")).await;
    let id = h.record_calendar("agent-a", "行程").await;
    let svc = h.gcal.service();
    let got = svc
        .rename(&spec("agent-a"), &id, " 行銷行事曆 ")
        .await
        .unwrap();
    assert_eq!(got, "行銷行事曆");
    assert_eq!(h.mock.calendar(&id).unwrap().summary, "行銷行事曆");
    assert_eq!(
        svc.status(&spec("agent-a")).await.unwrap(),
        CalendarStatus {
            connected: true,
            calendars: vec![info(&id, "行銷行事曆", true)]
        }
    );
}

#[tokio::test]
async fn invalid_or_duplicate_names_change_nothing() {
    let h = Harness::start().await;
    console_connect(&h, "agent-a", Some("c1")).await;
    let id = h.record_calendar("agent-a", "原名").await;
    h.record_calendar("agent-a", "專案 X").await;
    h.mock.clear_requests();
    let svc = h.gcal.service();
    let long = "長".repeat(agents_connector_gcal::MAX_CALENDAR_NAME_CHARS + 1);
    for bad in ["", "   ", "a\nb", long.as_str()] {
        assert_eq!(
            svc.rename(&spec("agent-a"), &id, bad).await,
            Err(CalendarError::InvalidName),
            "{bad:?}"
        );
    }
    assert_eq!(
        svc.rename(&spec("agent-a"), &id, " 專案 X ").await,
        Err(CalendarError::DuplicateName)
    );
    assert!(h.mock.calendar_requests().is_empty(), "Google not called");
    assert_eq!(h.calendars_of("agent-a").await[0].summary, "原名");
    assert_eq!(h.mock.calendar(&id).unwrap().summary, "原名");
}

#[tokio::test]
async fn unknown_calendar_ids_are_not_found() {
    let h = Harness::start().await;
    console_connect(&h, "agent-a", Some("c1")).await;
    console_connect(&h, "agent-b", Some("c2")).await;
    let b_cal = h.record_calendar("agent-b", "B").await;
    h.mock.clear_requests();
    let svc = h.gcal.service();
    for id in [b_cal.as_str(), "someone@example.com", ""] {
        let nf = CalendarError::CalendarNotFound(id.to_owned());
        assert_eq!(svc.rename(&spec("agent-a"), id, "X").await, Err(nf.clone()));
        assert_eq!(svc.set_default(&spec("agent-a"), id).await, Err(nf.clone()));
        assert_eq!(svc.remove(&spec("agent-a"), id).await, Err(nf));
    }
    assert!(h.mock.requests().is_empty());
    assert_eq!(h.calendars_of("agent-b").await.len(), 1);
    assert_eq!(h.mock.calendar(&b_cal).unwrap().summary, "B");
}

#[tokio::test]
async fn set_default_and_remove_work_while_disconnected() {
    let h = Harness::start().await;
    let a = h.record_calendar("agent-a", "行程").await;
    let b = h.record_calendar("agent-a", "專案 X").await;
    let c = h.record_calendar("agent-a", "專案 Y").await;
    let svc = h.gcal.service();
    svc.set_default(&spec("agent-a"), &b).await.unwrap();
    assert_eq!(
        svc.status(&spec("agent-a")).await.unwrap().calendars,
        vec![
            info(&a, "行程", false),
            info(&b, "專案 X", true),
            info(&c, "專案 Y", false)
        ]
    );
    // Removing the default: the oldest remaining one becomes the default;
    // the calendar stays at Google.
    svc.remove(&spec("agent-a"), &b).await.unwrap();
    assert_eq!(
        svc.status(&spec("agent-a")).await.unwrap().calendars,
        vec![info(&a, "行程", true), info(&c, "專案 Y", false)]
    );
    assert!(h.mock.calendar(&b).is_some());
    assert!(h.mock.requests().is_empty(), "store only");
    // Rename needs a connection.
    assert!(matches!(
        svc.rename(&spec("agent-a"), &a, "新名").await,
        Err(CalendarError::NotConnected(_))
    ));
}

#[tokio::test]
async fn rename_of_a_calendar_gone_at_google_removes_it() {
    let h = Harness::start().await;
    console_connect(&h, "agent-a", Some("c1")).await;
    let a = h.record_calendar("agent-a", "行程").await;
    let b = h.record_calendar("agent-a", "專案 X").await;
    h.mock.delete_calendar(&a);
    let svc = h.gcal.service();
    assert!(matches!(
        svc.rename(&spec("agent-a"), &a, "新名").await,
        Err(CalendarError::CalendarGone(_))
    ));
    assert_eq!(
        svc.status(&spec("agent-a")).await.unwrap().calendars,
        vec![info(&b, "專案 X", true)]
    );
}

#[tokio::test]
async fn forbidden_calendar_counts_as_gone_but_a_rate_limit_does_not() {
    let h = Harness::start().await;
    console_connect(&h, "agent-a", Some("c1")).await;
    let limited = h.record_calendar("agent-a", "忙碌").await;
    let forbidden = h.record_calendar("agent-a", "原名").await;
    h.mock.rate_limit_calendar(&limited);
    h.mock.forbid_calendar(&forbidden);
    let svc = h.gcal.service();
    assert!(matches!(
        svc.rename(&spec("agent-a"), &limited, "新名").await,
        Err(CalendarError::Google(_))
    ));
    assert!(matches!(
        svc.rename(&spec("agent-a"), &forbidden, "新名").await,
        Err(CalendarError::CalendarGone(_))
    ));
    assert_eq!(
        svc.status(&spec("agent-a")).await.unwrap().calendars,
        vec![info(&limited, "忙碌", true)]
    );
}

#[tokio::test]
async fn console_links_require_a_console_return_path() {
    let h = Harness::start().await;
    let err = h
        .gcal
        .service()
        .console_connect_link(&spec("agent-a"), "u", "https://evil.example/")
        .await
        .unwrap_err();
    assert!(matches!(err, CalendarError::Internal(_)), "{err:?}");
}
