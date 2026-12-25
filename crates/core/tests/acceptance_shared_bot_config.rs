//! Blind acceptance (shared-discord-bot D8): `[shared_bot]` config.

use std::collections::HashMap;

use agents_core::config::{Config, SharedBotSettings};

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
"#;

fn cfg(extra: &str) -> Config {
    Config::parse(&format!("{BASE}\n{extra}\n")).unwrap()
}

fn vars(tok: &str) -> HashMap<String, String> {
    HashMap::from([("DISCORD_BOT_TOKEN".to_owned(), tok.to_owned())])
}

#[test]
fn absent_section_is_none() {
    let c = cfg("");
    assert!(SharedBotSettings::resolve(&c, &vars("tok")).is_none());
}

#[test]
fn enabled_without_token_is_none_not_panic() {
    let c = cfg("[shared_bot]\nenabled = true");
    assert!(SharedBotSettings::resolve(&c, &HashMap::new()).is_none());
    assert!(SharedBotSettings::resolve(&c, &vars("")).is_none());
}

#[test]
fn disabled_with_token_is_none() {
    let c = cfg("[shared_bot]\nenabled = false");
    assert!(SharedBotSettings::resolve(&c, &vars("tok")).is_none());
}

#[test]
fn token_present_gives_settings_with_default_and_custom_max() {
    let c = cfg("[shared_bot]\nenabled = true");
    assert_eq!(
        SharedBotSettings::resolve(&c, &vars("tok"))
            .unwrap()
            .max_guilds,
        90
    );
    let c = cfg("[shared_bot]\nenabled = true\nmax_guilds = 7");
    assert_eq!(
        SharedBotSettings::resolve(&c, &vars("tok"))
            .unwrap()
            .max_guilds,
        7
    );
}

#[test]
fn zero_max_guilds_rejected() {
    let r = Config::parse(&format!(
        "{BASE}\n[shared_bot]\nenabled = true\nmax_guilds = 0\n"
    ));
    let err = r.unwrap_err();
    assert!(err.contains("max_guilds"), "{err}");
}

#[test]
fn debug_does_not_leak_token() {
    let c = cfg("[shared_bot]\nenabled = true");
    let s = SharedBotSettings::resolve(&c, &vars("SUPER-SECRET-TOKEN-123")).unwrap();
    assert!(!format!("{s:?}").contains("SUPER-SECRET-TOKEN-123"));
    assert!(!format!("{s:#?}").contains("SUPER-SECRET-TOKEN-123"));
}
