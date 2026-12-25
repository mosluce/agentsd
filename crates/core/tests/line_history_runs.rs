//! Blind acceptance (line-history-window D3): `[line] history_runs`.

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
"#;

fn cfg(extra: &str) -> Config {
    Config::parse(&format!("{BASE}\n{extra}\n")).unwrap()
}

fn runs(extra: &str) -> u32 {
    cfg(extra).line.expect("[line] present").history_runs
}

#[test]
fn defaults_to_ten() {
    assert_eq!(runs("[line]\nenabled = true"), 10);
}

#[test]
fn explicit_value_is_read() {
    assert_eq!(runs("[line]\nhistory_runs = 25"), 25);
    assert_eq!(runs("[line]\nhistory_runs = 1"), 1);
}

#[test]
fn zero_means_unlimited_and_parses() {
    assert_eq!(runs("[line]\nhistory_runs = 0"), 0);
}

#[test]
fn negative_or_non_integer_is_rejected() {
    let bad = |v: &str| Config::parse(&format!("{BASE}\n[line]\nhistory_runs = {v}\n")).is_err();
    assert!(bad("-1"));
    assert!(bad("\"ten\""));
}
