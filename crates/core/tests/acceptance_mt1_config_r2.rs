//! Round-2 black-box acceptance tests for multi-tenancy track "config" (design D4).

use std::collections::HashMap;

use agents_core::config::{Config, ConfigError, ConsoleSecrets, usd_to_micros};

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

fn text(extra: &str) -> String {
    format!("{BASE}\n{extra}\n")
}

fn rejection(extra: &str) -> Option<String> {
    Config::parse(&text(extra)).err()
}

fn parse(extra: &str) -> Config {
    let t = text(extra);
    Config::parse(&t).unwrap_or_else(|e| panic!("should parse: {e}\n{t}"))
}

#[test]
fn quota_toml_nan_and_inf_rejected() {
    for v in ["nan", "inf", "-inf", "+inf"] {
        let m = rejection(&format!("[tenants]\ndefault_monthly_quota_usd = {v}\n"))
            .unwrap_or_else(|| panic!("{v} must be rejected"));
        assert!(m.contains("default_monthly_quota_usd"), "{v}: {m}");
    }
}

#[test]
fn quota_negative_zero_is_zero() {
    let c = parse("[tenants]\ndefault_monthly_quota_usd = -0.0\n");
    assert_eq!(c.tenants.default_monthly_quota_micros(), 0);
    assert_eq!(usd_to_micros(-0.0), Ok(0));
}

#[test]
fn quota_integer_and_float_forms_equal() {
    let a = parse("[tenants]\ndefault_monthly_quota_usd = 7\n");
    let b = parse("[tenants]\ndefault_monthly_quota_usd = 7.0\n");
    assert_eq!(a.tenants.default_monthly_quota_micros(), 7_000_000);
    assert_eq!(b.tenants.default_monthly_quota_micros(), 7_000_000);
}

#[test]
fn quota_rounds_to_nearest_micro() {
    assert_eq!(usd_to_micros(2.9999996), Ok(3_000_000));
    assert_eq!(usd_to_micros(0.3), Ok(300_000));
    assert_eq!(usd_to_micros(1.000001), Ok(1_000_001));
    assert_eq!(usd_to_micros(9_000_000.0), Ok(9_000_000_000_000));
}

#[test]
fn console_whitespace_only_client_id_rejected() {
    let m = rejection("[console]\nclient_id = \"   \"\n").expect("rejected");
    assert!(m.contains("client_id"), "{m}");
}

#[test]
fn console_wrong_type_rejected() {
    assert!(rejection("[console]\nclient_id = 123\n").is_some());
}

#[test]
fn console_client_secret_key_not_accepted_in_file() {
    // Secrets must come from the environment, never from the config file.
    let m = rejection("[console]\nclient_id = \"1\"\nclient_secret = \"hunter2\"\n")
        .expect("client_secret in file must be rejected");
    assert!(!m.contains("hunter2"), "{m}");
}

#[test]
fn concurrent_runs_too_large_for_u32_rejected() {
    assert!(rejection("[tenants]\ndefault_max_concurrent_runs = 99999999999\n").is_some());
}

#[test]
fn concurrent_runs_float_rejected() {
    assert!(rejection("[tenants]\ndefault_max_concurrent_runs = 2.5\n").is_some());
}

#[test]
fn full_max_resources_parses() {
    let c = parse("[tenants]\nmax_resources = { cpus = 2.0, memory_mb = 4096, pids = 1024 }\n");
    assert_eq!(c.tenants.max_resources.memory_mb, 4096);
    assert_eq!(c.tenants.max_resources.cpus, 2.0);
    assert_eq!(c.tenants.max_resources.pids, 1024);
}

#[test]
fn max_resources_unknown_key_rejected() {
    assert!(rejection("[tenants]\nmax_resources = { gpus = 1 }\n").is_some());
}

#[test]
fn max_resources_negative_pids_and_cpus_rejected() {
    let m = rejection("[tenants]\nmax_resources = { cpus = 1.0, memory_mb = 2048, pids = -5 }\n")
        .expect("rejected");
    assert!(m.contains("pids"), "{m}");
    let m = rejection("[tenants]\nmax_resources = { cpus = -1.0, memory_mb = 2048, pids = 512 }\n")
        .expect("rejected");
    assert!(m.contains("cpus"), "{m}");
    assert!(
        rejection("[tenants]\nmax_resources = { cpus = nan, memory_mb = 2048, pids = 512 }\n")
            .is_some()
    );
}

#[test]
fn each_default_resource_overflow_names_its_own_field() {
    for (limits, max, field) in [
        (
            "cpus = 4.0, memory_mb = 2048, pids = 512",
            "cpus = 2.0, memory_mb = 4096, pids = 1000",
            "cpus",
        ),
        (
            "cpus = 1.0, memory_mb = 8192, pids = 512",
            "cpus = 2.0, memory_mb = 4096, pids = 1000",
            "memory_mb",
        ),
        (
            "cpus = 1.0, memory_mb = 2048, pids = 2000",
            "cpus = 2.0, memory_mb = 4096, pids = 1000",
            "pids",
        ),
    ] {
        let m = rejection(&format!(
            "[limits]\nresources = {{ {limits} }}\n[tenants]\nmax_resources = {{ {max} }}\n"
        ))
        .unwrap_or_else(|| panic!("{field} overflow must be rejected"));
        assert!(m.contains(field), "{field}: {m}");
    }
}

#[test]
fn multiple_problems_reported_together() {
    let m = rejection("[console]\nclient_id = \"\"\n[tenants]\ndefault_max_concurrent_runs = 0\n")
        .expect("rejected");
    assert!(
        m.contains("client_id") && m.contains("default_max_concurrent_runs"),
        "{m}"
    );
}

#[test]
fn config_without_console_validates() {
    let c = parse("");
    assert!(c.console.is_none());
}

#[test]
fn console_secret_error_names_variable_only() {
    let mut vars = HashMap::new();
    vars.insert("OTHER_TOKEN".to_owned(), "bot-token-value".to_owned());
    vars.insert("OTHER_SECRET".to_owned(), "other-value".to_owned());
    let e = ConsoleSecrets::from_map(&vars).unwrap_err();
    assert!(matches!(
        e,
        ConfigError::MissingEnv("DISCORD_CLIENT_SECRET")
    ));
    let s = e.to_string();
    assert!(s.contains("DISCORD_CLIENT_SECRET"), "{s}");
    assert!(
        !s.contains("bot-token-value") && !s.contains("other-value"),
        "{s}"
    );
}

#[test]
fn console_secret_debug_redacts_and_roundtrips() {
    let mut vars = HashMap::new();
    vars.insert("DISCORD_CLIENT_SECRET".to_owned(), "s3cr3t-xyz".to_owned());
    let s = ConsoleSecrets::from_map(&vars).unwrap();
    assert_eq!(s.discord_client_secret, "s3cr3t-xyz");
    assert!(!format!("{s:?}").contains("s3cr3t-xyz"));
    assert!(!format!("{s:#?}").contains("s3cr3t-xyz"));
}

#[test]
fn load_from_file_applies_new_sections() {
    let dir = std::env::temp_dir().join(format!("mt1cfg-r2-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join("agents.toml");
    std::fs::write(
        &p,
        text("[console]\nclient_id = \"9\"\n[tenants]\ndefault_monthly_quota_usd = 0.5\n"),
    )
    .unwrap();
    let c = Config::load(&p).expect("load");
    assert_eq!(c.console.unwrap().client_id, "9");
    assert_eq!(c.tenants.default_monthly_quota_micros(), 500_000);
    std::fs::remove_dir_all(&dir).ok();
}
