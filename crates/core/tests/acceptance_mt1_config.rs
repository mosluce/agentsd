//! Black-box acceptance tests for multi-tenancy track "config" (design D4).

use std::collections::HashMap;

use agents_core::ResourceLimits;
use agents_core::config::{Config, ConsoleSecrets, usd_to_micros};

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

fn parse(extra: &str) -> Config {
    let t = text(extra);
    Config::parse(&t).unwrap_or_else(|e| panic!("should parse: {e}\n{t}"))
}

/// Error message if rejected at parse or validate time.
fn rejection(extra: &str) -> Option<String> {
    Config::parse(&text(extra)).err()
}

#[test]
fn defaults_without_sections() {
    let c = parse("");
    assert!(c.console.is_none());
    assert_eq!(c.tenants.default_monthly_quota_micros(), 50_000_000);
    assert_eq!(c.tenants.default_max_concurrent_runs, 2);
    assert_eq!(c.tenants.max_resources, ResourceLimits::default());
    assert_eq!(c.tenants.max_resources, c.limits.resources);
}

#[test]
fn console_parses_and_validates() {
    let c = parse("[console]\nclient_id = \"12345\"\n");
    assert_eq!(c.console.as_ref().unwrap().client_id, "12345");
}

#[test]
fn console_empty_client_id_rejected() {
    let m = rejection("[console]\nclient_id = \"\"\n").expect("rejected");
    assert!(m.contains("client_id"), "{m}");
}

#[test]
fn console_missing_client_id_rejected() {
    assert!(rejection("[console]\n").is_some());
}

#[test]
fn console_unknown_key_rejected() {
    assert!(rejection("[console]\nclient_id = \"1\"\nclient_secret = \"x\"\n").is_some());
}

#[test]
fn tenants_full_parse() {
    let c = parse(
        "[tenants]\ndefault_monthly_quota_usd = 12.5\ndefault_max_concurrent_runs = 4\n\
         [tenants.max_resources]\ncpus = 4.0\nmemory_mb = 8192\npids = 2048\n",
    );
    assert_eq!(c.tenants.default_monthly_quota_micros(), 12_500_000);
    assert_eq!(c.tenants.default_max_concurrent_runs, 4);
    assert_eq!(c.tenants.max_resources.cpus, 4.0);
    assert_eq!(c.tenants.max_resources.memory_mb, 8192);
    assert_eq!(c.tenants.max_resources.pids, 2048);
}

#[test]
fn tenants_partial_keeps_other_defaults() {
    let c = parse("[tenants]\ndefault_max_concurrent_runs = 7\n");
    assert_eq!(c.tenants.default_max_concurrent_runs, 7);
    assert_eq!(c.tenants.default_monthly_quota_micros(), 50_000_000);
}

#[test]
fn tenants_unknown_key_rejected() {
    assert!(rejection("[tenants]\nbogus = 1\n").is_some());
}

#[test]
fn quota_zero_allowed() {
    let c = parse("[tenants]\ndefault_monthly_quota_usd = 0\n");
    assert_eq!(c.tenants.default_monthly_quota_micros(), 0);
}

#[test]
fn quota_negative_rejected_naming_field() {
    let m = rejection("[tenants]\ndefault_monthly_quota_usd = -1\n").expect("rejected");
    assert!(m.contains("default_monthly_quota_usd"), "{m}");
}

#[test]
fn quota_conversion_exact() {
    assert_eq!(usd_to_micros(50.0), Ok(50_000_000));
    assert_eq!(usd_to_micros(0.000001), Ok(1));
    assert_eq!(usd_to_micros(0.0), Ok(0));
    assert_eq!(usd_to_micros(0.1 + 0.2), Ok(300_000));
    assert_eq!(usd_to_micros(19.99), Ok(19_990_000));
    assert_eq!(usd_to_micros(1234.567891), Ok(1_234_567_891));
    assert_eq!(usd_to_micros(0.0000004), Ok(0));
    assert_eq!(usd_to_micros(0.0000006), Ok(1));
    assert!(usd_to_micros(-0.000001).is_err());
    assert!(usd_to_micros(f64::NAN).is_err());
    assert!(usd_to_micros(f64::INFINITY).is_err());
    assert!(usd_to_micros(f64::NEG_INFINITY).is_err());
    assert!(usd_to_micros(1e30).is_err());
}

#[test]
fn quota_huge_rejected_by_validate() {
    let m = rejection("[tenants]\ndefault_monthly_quota_usd = 1e30\n").expect("rejected");
    assert!(m.contains("default_monthly_quota_usd"), "{m}");
}

#[test]
fn quota_non_numeric_rejected() {
    assert!(rejection("[tenants]\ndefault_monthly_quota_usd = \"fifty\"\n").is_some());
}

#[test]
fn concurrent_runs_zero_rejected() {
    let m = rejection("[tenants]\ndefault_max_concurrent_runs = 0\n").expect("rejected");
    assert!(m.contains("default_max_concurrent_runs"), "{m}");
}

#[test]
fn concurrent_runs_negative_rejected() {
    assert!(rejection("[tenants]\ndefault_max_concurrent_runs = -1\n").is_some());
}

#[test]
fn concurrent_runs_one_ok() {
    assert!(rejection("[tenants]\ndefault_max_concurrent_runs = 1\n").is_none());
}

#[test]
fn default_resources_exceeding_max_name_field() {
    for (extra, field) in [
        (
            "[tenants.max_resources]\ncpus = 0.5\nmemory_mb = 2048\npids = 512\n",
            "cpus",
        ),
        (
            "[tenants.max_resources]\ncpus = 1.0\nmemory_mb = 1024\npids = 512\n",
            "memory_mb",
        ),
        (
            "[tenants.max_resources]\ncpus = 1.0\nmemory_mb = 2048\npids = 100\n",
            "pids",
        ),
    ] {
        let m = rejection(extra).unwrap_or_else(|| panic!("{field} should be rejected"));
        assert!(m.contains(field), "{field}: {m}");
    }
}

#[test]
fn custom_default_resources_within_custom_max_ok() {
    let extra = "[limits.resources]\ncpus = 2.0\nmemory_mb = 4096\npids = 1024\n\
                 [tenants.max_resources]\ncpus = 4.0\nmemory_mb = 8192\npids = 2048\n";
    assert!(rejection(extra).is_none());
}

#[test]
fn custom_default_resources_exceed_default_max_rejected() {
    let m = rejection("[limits.resources]\ncpus = 8.0\nmemory_mb = 2048\npids = 512\n")
        .expect("rejected");
    assert!(m.contains("cpus"), "{m}");
}

#[test]
fn max_resources_equal_to_default_ok() {
    assert!(
        rejection("[tenants.max_resources]\ncpus = 1.0\nmemory_mb = 2048\npids = 512\n").is_none()
    );
}

#[test]
fn max_resources_zero_rejected() {
    let extra = "[limits.resources]\ncpus = 0.0\nmemory_mb = 0\npids = 0\n\
                 [tenants.max_resources]\ncpus = 0.0\nmemory_mb = 0\npids = 0\n";
    assert!(rejection(extra).is_some());
}

#[test]
fn console_secret_missing_names_variable() {
    let e = ConsoleSecrets::from_map(&HashMap::new())
        .unwrap_err()
        .to_string();
    assert!(e.contains("DISCORD_CLIENT_SECRET"), "{e}");
}

#[test]
fn console_secret_empty_counts_as_missing() {
    let vars = HashMap::from([("DISCORD_CLIENT_SECRET".to_owned(), String::new())]);
    assert!(ConsoleSecrets::from_map(&vars).is_err());
}

#[test]
fn console_secret_read_and_never_debug_printed() {
    let vars = HashMap::from([(
        "DISCORD_CLIENT_SECRET".to_owned(),
        "s3cr3t-value-xyz".to_owned(),
    )]);
    let s = ConsoleSecrets::from_map(&vars).unwrap();
    assert_eq!(s.discord_client_secret, "s3cr3t-value-xyz");
    assert!(!format!("{s:?}").contains("s3cr3t-value-xyz"));
}

#[test]
fn errors_never_contain_secret_values() {
    let vars = HashMap::from([("OTHER".to_owned(), "s3cr3t-value-xyz".to_owned())]);
    let e = ConsoleSecrets::from_map(&vars).unwrap_err().to_string();
    assert!(!e.contains("s3cr3t-value-xyz"));
}

#[test]
fn legacy_agent_and_discord_blocks_are_rejected_with_console_pointer() {
    let m = rejection(
        "[console]\nclient_id = \"1\"\n[tenants]\ndefault_monthly_quota_usd = 1\n\
         [discord]\nallowed_guilds = [\"111\"]\n\
         [[agent]]\nid = \"a\"\nname = \"a\"\ninstructions = \"VALUE-42\"\n",
    )
    .expect("rejected");
    assert!(m.contains("[[agent]]") && m.contains("[discord]"), "{m}");
    assert!(m.contains("web console"), "{m}");
    assert!(!m.contains("111") && !m.contains("VALUE-42"), "{m}");
}

#[test]
fn example_config_parses_and_validates() {
    let p = concat!(env!("CARGO_MANIFEST_DIR"), "/../../agents.example.toml");
    let t = std::fs::read_to_string(p).unwrap();
    let c = Config::parse(&t).expect("example parses");
    assert!(c.console.is_some());
    assert_eq!(c.tenants.default_monthly_quota_micros(), 50_000_000);
}

#[test]
fn example_and_docs_mention_new_sections() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
    let ex = std::fs::read_to_string(format!("{root}/agents.example.toml")).unwrap();
    assert!(ex.contains("[console]") && ex.contains("[tenants]"));
    let doc = std::fs::read_to_string(format!("{root}/docs/configuration.md")).unwrap();
    assert!(doc.contains("DISCORD_CLIENT_SECRET") && doc.contains("[tenants]"));
}
