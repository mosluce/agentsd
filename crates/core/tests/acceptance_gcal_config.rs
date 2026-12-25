//! Blind acceptance (google-calendar-connector D7): `[google]` calendar
//! switch and time zone, through the public `Config::parse`.

use agents_core::config::Config;

const BASE: &str = r#"
data_dir = "/var/lib/agents"
public_url = "https://agents.example.com"

[runtime_image]
image = "agents-tools:0.1.0"

[model_provider]
kind = "anthropic"
model = "claude-opus-5-5"
[model_provider.price]
input_per_mtok_micros = 4000000
output_per_mtok_micros = 20000000
cache_write_per_mtok_micros = 5000000
cache_read_per_mtok_micros = 200000

[google]
client_id = "cid"
api_key = "key"
project_number = "123"
"#;

fn with(extra: &str) -> String {
    format!("{BASE}{extra}\n")
}

#[test]
fn defaults_are_disabled_and_utc() {
    let g = Config::parse(&with("")).unwrap().google.unwrap();
    assert!(!g.calendar);
    assert_eq!(g.calendar_time_zone(), "UTC");
}

#[test]
fn explicit_enable_and_taipei_zone_load() {
    let g = Config::parse(&with(
        "calendar = true\ncalendar_time_zone = \"Asia/Taipei\"",
    ))
    .unwrap()
    .google
    .unwrap();
    assert!(g.calendar);
    assert_eq!(g.calendar_time_zone(), "Asia/Taipei");
}

#[test]
fn enable_without_zone_uses_utc() {
    let g = Config::parse(&with("calendar = true"))
        .unwrap()
        .google
        .unwrap();
    assert!(g.calendar);
    assert_eq!(g.calendar_time_zone(), "UTC");
}

#[test]
fn invalid_zone_is_rejected() {
    for bad in ["Mars/Base", "Not A Zone", ""] {
        let err = Config::parse(&with(&format!("calendar_time_zone = \"{bad}\""))).unwrap_err();
        assert!(err.contains("calendar_time_zone"), "{bad}: {err}");
    }
}

#[test]
fn unknown_google_key_is_still_rejected() {
    assert!(Config::parse(&with("calendar_enabled = true")).is_err());
    assert!(Config::parse(&with("calendar = true\nattendees = true")).is_err());
}

#[test]
fn wrong_type_is_rejected() {
    assert!(Config::parse(&with("calendar = \"yes\"")).is_err());
}
