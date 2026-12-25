//! Blind acceptance tests for the `[trace]` config table.

use agents_core::config::Config;

const BASE: &str = r#"
data_dir = "/var/lib/agents"
public_url = "https://agents.example.com"

[runtime_image]
image = "agents-tools:0.1.0"

[model_provider]
kind = "anthropic"
model = "claude-opus-5-5"
price.input_per_mtok_micros = 4000000
price.output_per_mtok_micros = 20000000
price.cache_write_per_mtok_micros = 5000000
price.cache_read_per_mtok_micros = 200000
"#;

#[test]
fn defaults_enabled_90_days() {
    let c = Config::parse(BASE).unwrap();
    assert!(c.trace.enabled);
    assert_eq!(c.trace.retention_days, 90);
}

#[test]
fn zero_retention_rejected() {
    assert!(Config::parse(&format!("{BASE}\n[trace]\nretention_days = 0\n")).is_err());
}

#[test]
fn can_disable_and_set_retention() {
    let c = Config::parse(&format!(
        "{BASE}\n[trace]\nenabled = false\nretention_days = 7\n"
    ))
    .unwrap();
    assert!(!c.trace.enabled);
    assert_eq!(c.trace.retention_days, 7);
}
