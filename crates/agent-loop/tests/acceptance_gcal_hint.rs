//! Blind tests: google-calendar-connector, requirement "引導使用者啟用
//! Calendar" and design D8 (system prompt hint).

use agents_agent_loop::PlatformFeatures;
use agents_agent_loop::prompt::{system_blocks, system_blocks_with};
use agents_core::testing::agent_spec;

fn text(connectors: &[&str], gdrive: bool, gcal: bool) -> String {
    let mut a = agent_spec("a");
    a.connectors = connectors.iter().map(|c| (*c).to_owned()).collect();
    serde_json::to_string(&system_blocks_with(
        &a,
        &PlatformFeatures {
            gdrive,
            gcal,
            github: false,
        },
    ))
    .unwrap()
}

#[test]
fn calendar_hint_when_platform_on_and_agent_without_gcal() {
    let t = text(&[], false, true);
    assert!(t.contains("connect Google Calendar there"));
    assert!(t.contains("the agent can create its own calendars"));
    assert!(!t.contains("you get your own calendar"));
    assert!(!t.contains("connect Google Drive there"));
}

#[test]
fn no_calendar_hint_when_platform_off() {
    for conns in [vec![], vec!["gdrive"], vec!["gcal"], vec!["gdrive", "gcal"]] {
        for gdrive in [false, true] {
            assert!(!text(&conns, gdrive, false).contains("connect Google Calendar there"));
        }
    }
    let a = agent_spec("a");
    assert!(
        !serde_json::to_string(&system_blocks(&a))
            .unwrap()
            .contains("connect Google Calendar there")
    );
}

#[test]
fn no_calendar_hint_when_agent_has_gcal() {
    for gdrive in [false, true] {
        assert!(!text(&["gcal"], gdrive, true).contains("connect Google Calendar there"));
    }
}

#[test]
fn drive_hint_unchanged_in_all_combinations() {
    for conns in [vec![], vec!["gdrive"], vec!["gcal"], vec!["gdrive", "gcal"]] {
        for gcal in [false, true] {
            let want = !conns.contains(&"gdrive");
            assert_eq!(
                text(&conns, true, gcal).contains("connect Google Drive there"),
                want
            );
            assert!(!text(&conns, false, gcal).contains("connect Google Drive there"));
        }
    }
}

#[test]
fn output_is_deterministic() {
    for gdrive in [false, true] {
        for gcal in [false, true] {
            assert_eq!(text(&[], gdrive, gcal), text(&[], gdrive, gcal));
        }
    }
}
