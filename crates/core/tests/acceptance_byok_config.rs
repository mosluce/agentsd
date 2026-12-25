//! Blind acceptance tests for the platform-level OpenAI configuration
//! (spec model-provider「平台層 provider 設定」, design D4).

use std::path::PathBuf;

use agents_core::config::{Config, ProviderKind};

const BASE: &str = r#"
data_dir = "/var/lib/agents"
public_url = "https://agents.example.com"
[runtime_image]
image = "x:1"
"#;

const ANTHROPIC: &str = "[model_provider]\nkind = \"anthropic\"\nmodel = \"claude-opus-5-5\"\nprice.input_per_mtok_micros = 4000000\nprice.output_per_mtok_micros = 20000000\nprice.cache_write_per_mtok_micros = 5000000\nprice.cache_read_per_mtok_micros = 200000\n";
const BEDROCK: &str = "[model_provider]\nkind = \"bedrock\"\nregion = \"us-east-1\"\nmodel = \"claude-sonnet-5\"\nprice.input_per_mtok_micros = 4000000\nprice.output_per_mtok_micros = 20000000\nprice.cache_write_per_mtok_micros = 5000000\nprice.cache_read_per_mtok_micros = 200000\n";

fn parse(provider: &str, extra: &str) -> Result<Config, String> {
    Config::parse(&format!("{BASE}{provider}{extra}"))
}

#[test]
fn existing_configs_without_openai_table_still_load() {
    for p in [ANTHROPIC, BEDROCK] {
        let c = parse(p, "").unwrap();
        assert!(c.model_provider.openai.is_none());
    }
}

#[test]
fn openai_table_parses_for_both_claude_provider_kinds() {
    for (p, kind) in [
        (ANTHROPIC, ProviderKind::Anthropic),
        (BEDROCK, ProviderKind::Bedrock),
    ] {
        let c = parse(p, "\n[model_provider.openai]\n").unwrap();
        assert_eq!(c.model_provider.kind, kind);
        let o = c.model_provider.openai.as_ref().expect("openai enabled");
        assert!(o.base_url.is_none());

        let c = parse(
            p,
            "\n[model_provider.openai]\nbase_url = \"http://127.0.0.1:9999\"\n",
        )
        .unwrap();
        assert_eq!(c.model_provider.kind, kind);
        assert_eq!(
            c.model_provider.openai.unwrap().base_url.as_deref(),
            Some("http://127.0.0.1:9999")
        );
    }
}

#[test]
fn unknown_fields_in_openai_table_are_rejected() {
    for p in [ANTHROPIC, BEDROCK] {
        let err = parse(p, "\n[model_provider.openai]\napi_key = \"sk-test-FAKE\"\n").unwrap_err();
        assert!(err.contains("api_key"), "{err}");
        assert!(
            !err.contains("sk-test-FAKE"),
            "value must not be echoed: {err}"
        );
        assert!(parse(p, "\n[model_provider.openai]\nregion = \"x\"\n").is_err());
    }
}

#[test]
fn kind_openai_in_model_provider_is_rejected_helpfully() {
    let err = Config::parse(&format!(
        "{BASE}[model_provider]\nkind = \"openai\"\nmodel = \"claude-opus-5-5\"\nprice.input_per_mtok_micros = 1\nprice.output_per_mtok_micros = 1\nprice.cache_write_per_mtok_micros = 1\nprice.cache_read_per_mtok_micros = 1\n"
    ))
    .unwrap_err();
    assert!(
        err.contains("workspace's own key"),
        "message should say OpenAI needs a workspace key: {err}"
    );
}

#[test]
fn legacy_pricing_with_provider_openai_is_rejected() {
    // `[[pricing]]` is gone (platform-fixed-model): the platform meters
    // only its own model, tenant OpenAI keys are never priced.
    let extra = r#"
[[pricing]]
provider = "openai"
model = "gpt-6.1-sol"
input_per_mtok_micros = 2000000
output_per_mtok_micros = 10000000
cache_write_per_mtok_micros = 0
cache_read_per_mtok_micros = 100000
"#;
    for p in [ANTHROPIC, BEDROCK] {
        let err = parse(p, extra).unwrap_err();
        assert!(err.contains("model_provider.price"), "{err}");
    }
}

#[test]
fn the_openai_table_does_not_enable_a_platform_openai_pricing_entry() {
    for p in [ANTHROPIC, BEDROCK] {
        let c = parse(p, "\n[model_provider.openai]\n").unwrap();
        let pricing = c.platform_pricing();
        assert_eq!(pricing.len(), 1);
        assert_ne!(pricing[0].provider, ProviderKind::OpenAi);
    }
}

#[test]
fn example_config_parses_with_one_platform_model_and_no_openai_pricing() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../agents.example.toml");
    let c = Config::load(&path).expect("agents.example.toml must load");
    let pricing = c.platform_pricing();
    assert_eq!(pricing.len(), 1);
    assert_ne!(pricing[0].provider, ProviderKind::OpenAi);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("model_provider.openai"));
    assert!(!text.contains("[[pricing]]\n"));
}
