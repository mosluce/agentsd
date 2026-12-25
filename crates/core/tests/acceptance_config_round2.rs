//! Round-2 black-box acceptance tests for the agent-tool-loop configuration
//! track: edge cases not covered by `acceptance_config.rs`, combined error
//! reporting, file loading, and secret handling of `ProviderSecrets`.

use std::collections::HashMap;
use std::process::Command;

use agents_core::config::{BedrockAuth, Config, ConfigError, ProviderKind, ProviderSecrets};

const SECRET_API_KEY: &str = "sk-ant-api03-ROUND2-SECRET-3333";
const SECRET_BEARER: &str = "ABSKround2-bearer-SECRET-4444";
const SECRET_AWS: &str = "wJalrXUtnFEMI-ROUND2-SECRET";

const BASE: &str = r#"
data_dir = "/var/lib/agents"
public_url = "https://agents.example.com"

[runtime_image]
image = "agents-tools:0.1.0"
"#;

/// `BASE` + `extra`, with a default `[model_provider]` unless `extra` has one
/// (the table is required).
fn full(extra: &str) -> String {
    if extra.contains("[model_provider]") {
        format!("{BASE}{extra}")
    } else {
        format!(
            "{BASE}[model_provider]\nkind = \"anthropic\"\nmodel = \"claude-opus-5-5\"\nprice.input_per_mtok_micros = 4000000\nprice.output_per_mtok_micros = 20000000\nprice.cache_write_per_mtok_micros = 5000000\nprice.cache_read_per_mtok_micros = 200000\n{extra}"
        )
    }
}

fn parse(extra: &str) -> Config {
    let text = full(extra);
    Config::parse(&text).unwrap_or_else(|e| panic!("expected config to parse: {e}\n{text}"))
}

fn parse_err(extra: &str) -> String {
    let text = full(extra);
    match Config::parse(&text) {
        Ok(_) => panic!("expected config to be rejected:\n{text}"),
        Err(e) => e,
    }
}

fn pricing(provider: &str, model: &str) -> String {
    format!(
        "\n[[pricing]]\nprovider = \"{provider}\"\nmodel = \"{model}\"\n\
         input_per_mtok_micros = 1\noutput_per_mtok_micros = 2\n\
         cache_write_per_mtok_micros = 3\ncache_read_per_mtok_micros = 4\n"
    )
}

const BEDROCK: &str = "[model_provider]\nkind = \"bedrock\"\nregion = \"eu-west-1\"\nmodel = \"claude-sonnet-5\"\nprice.input_per_mtok_micros = 4000000\nprice.output_per_mtok_micros = 20000000\nprice.cache_write_per_mtok_micros = 5000000\nprice.cache_read_per_mtok_micros = 200000\n";

// ---------------------------------------------------------------- [model_provider]

#[test]
fn bedrock_empty_or_blank_region_is_rejected() {
    for region in ["", "   "] {
        let err = parse_err(&format!(
            "[model_provider]\nkind = \"bedrock\"\nregion = \"{region}\"\nmodel = \"claude-sonnet-5\"\nprice.input_per_mtok_micros = 4000000\nprice.output_per_mtok_micros = 20000000\nprice.cache_write_per_mtok_micros = 5000000\nprice.cache_read_per_mtok_micros = 200000\n"
        ));
        assert!(err.contains("region"), "error should name `region`: {err}");
    }
}

#[test]
fn provider_enums_parse_to_the_named_variants() {
    let cfg = parse(
        "[model_provider]\nkind = \"anthropic\"\nmodel = \"claude-opus-5-5\"\nprice.input_per_mtok_micros = 4000000\nprice.output_per_mtok_micros = 20000000\nprice.cache_write_per_mtok_micros = 5000000\nprice.cache_read_per_mtok_micros = 200000\n",
    );
    assert_eq!(cfg.model_provider.kind, ProviderKind::Anthropic);
    assert_eq!(cfg.model_provider.region, None);
    let cfg = parse(BEDROCK);
    assert_eq!(cfg.model_provider.kind, ProviderKind::Bedrock);
    assert_eq!(cfg.model_provider.auth, BedrockAuth::Sigv4);
    let cfg = parse(&format!("{BEDROCK}auth = \"bearer\"\n"));
    assert_eq!(cfg.model_provider.auth, BedrockAuth::Bearer);
    // The default is Anthropic even without the table.
    assert_eq!(parse("").model_provider.kind, ProviderKind::Anthropic);
}

#[test]
fn provider_kind_displays_as_its_config_spelling() {
    assert_eq!(ProviderKind::Anthropic.to_string(), "anthropic");
    assert_eq!(ProviderKind::Bedrock.to_string(), "bedrock");
}

#[test]
fn model_provider_rejects_inline_secret_fields() {
    // spec model-provider: provider secrets MUST NOT be written in the config.
    for field in [
        "api_key = \"x\"",
        "bearer_token = \"x\"",
        "aws_access_key_id = \"x\"",
        "aws_secret_access_key = \"x\"",
    ] {
        let err = parse_err(&format!("{BEDROCK}{field}\n"));
        assert!(!err.is_empty(), "`{field}` must be rejected");
    }
}

#[test]
fn structural_problems_are_reported_all_at_once() {
    // Bedrock without region AND an empty model: one error message must
    // mention every problem.
    let err = parse_err(
        "[model_provider]\nkind = \"bedrock\"\nmodel = \" \"\nprice.input_per_mtok_micros = 1\nprice.output_per_mtok_micros = 2\nprice.cache_write_per_mtok_micros = 3\nprice.cache_read_per_mtok_micros = 4\n",
    );
    for needle in ["region", "model"] {
        assert!(err.contains(needle), "missing `{needle}` in: {err}");
    }
}

#[test]
fn legacy_pricing_table_is_rejected_with_a_pointer_to_the_price_table() {
    let err = parse_err(&pricing("anthropic", "claude-opus-5-5"));
    assert!(err.contains("[[pricing]]"), "{err}");
    assert!(err.contains("model_provider.price"), "{err}");
}

#[test]
fn platform_price_values_parse_exactly() {
    let big = i64::MAX;
    let cfg = parse(&format!(
        "[model_provider]\nkind = \"anthropic\"\nmodel = \"claude-opus-5-5\"\n\
         price.input_per_mtok_micros = {big}\nprice.output_per_mtok_micros = 0\n\
         price.cache_write_per_mtok_micros = 0\nprice.cache_read_per_mtok_micros = 0\n"
    ));
    let pricing = cfg.platform_pricing();
    assert_eq!(pricing.len(), 1);
    assert_eq!(pricing[0].input_per_mtok_micros, big as u64);
    assert_eq!(pricing[0].output_per_mtok_micros, 0);
    assert_eq!(pricing[0].provider, ProviderKind::Anthropic);
    assert_eq!(pricing[0].model, "claude-opus-5-5");
}

#[test]
fn pricing_as_inline_table_instead_of_array_is_rejected() {
    assert!(Config::parse(&format!("{BASE}\n[pricing]\nprovider = \"anthropic\"\n")).is_err());
}

#[test]
fn load_reports_file_path_for_model_provider_errors() {
    let dir = std::env::temp_dir().join(format!("agents-acc-r2-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("bad-provider.toml");
    std::fs::write(
        &path,
        format!("{BASE}[model_provider]\nkind = \"bedrock\"\nmodel = \"claude-sonnet-5\"\nprice.input_per_mtok_micros = 4000000\nprice.output_per_mtok_micros = 20000000\nprice.cache_write_per_mtok_micros = 5000000\nprice.cache_read_per_mtok_micros = 200000\n"),
    )
    .unwrap();
    let err = Config::load(&path).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("bad-provider.toml"), "{msg}");
    assert!(msg.contains("region"), "{msg}");
    std::fs::remove_dir_all(&dir).ok();
}

// ---------------------------------------------------------------- [limits]

#[test]
fn limits_overflowing_values_are_rejected() {
    // max_model_calls is a u32 count: values beyond u32 must not wrap.
    assert!(Config::parse(&full("[limits]\nmax_model_calls = 4294967296\n")).is_err());
    assert!(Config::parse(&full("[limits]\nmax_model_calls = 1.5\n")).is_err());
}

// ---------------------------------------------------------------- ProviderSecrets

fn vars(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

fn all_secrets() -> HashMap<String, String> {
    vars(&[
        ("ANTHROPIC_API_KEY", SECRET_API_KEY),
        ("AWS_BEARER_TOKEN_BEDROCK", SECRET_BEARER),
        ("AWS_SECRET_ACCESS_KEY", SECRET_AWS),
    ])
}

fn assert_clean(s: &str) {
    for secret in [SECRET_API_KEY, SECRET_BEARER, SECRET_AWS] {
        assert!(!s.contains(secret), "secret leaked: {s}");
    }
}

#[test]
fn provider_secrets_debug_is_redacted_in_every_format() {
    for (kind, auth) in [
        (ProviderKind::Anthropic, BedrockAuth::Sigv4),
        (ProviderKind::Bedrock, BedrockAuth::Bearer),
        (ProviderKind::Bedrock, BedrockAuth::Sigv4),
    ] {
        let s = ProviderSecrets::from_map(kind, auth, &all_secrets()).unwrap();
        assert_clean(&format!("{s:?}"));
        assert_clean(&format!("{s:#?}"));
        assert_clean(&format!("{:?}", s.clone()));
        assert_clean(&format!("{:?}", Some(&s)));
        assert_clean(&format!("{:?}", vec![s.clone()]));
    }
}

#[test]
fn provider_secrets_selects_the_secret_for_the_configured_provider() {
    let a = ProviderSecrets::from_map(ProviderKind::Anthropic, BedrockAuth::Sigv4, &all_secrets())
        .unwrap();
    assert_eq!(
        a,
        ProviderSecrets::AnthropicApiKey(SECRET_API_KEY.to_owned())
    );
    let b = ProviderSecrets::from_map(ProviderKind::Bedrock, BedrockAuth::Bearer, &all_secrets())
        .unwrap();
    assert_eq!(
        b,
        ProviderSecrets::BedrockBearerToken(SECRET_BEARER.to_owned())
    );
    let c = ProviderSecrets::from_map(ProviderKind::Bedrock, BedrockAuth::Sigv4, &all_secrets())
        .unwrap();
    assert_eq!(c, ProviderSecrets::BedrockSigv4);
}

#[test]
fn anthropic_ignores_auth_setting_and_requires_api_key() {
    // auth is only meaningful for bedrock: a bearer token must not satisfy
    // the anthropic provider.
    let only_bearer = vars(&[("AWS_BEARER_TOKEN_BEDROCK", SECRET_BEARER)]);
    let err = ProviderSecrets::from_map(ProviderKind::Anthropic, BedrockAuth::Bearer, &only_bearer)
        .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("ANTHROPIC_API_KEY"), "{msg}");
    assert_clean(&msg);
    assert_clean(&format!("{err:?}"));
}

#[test]
fn bedrock_bearer_empty_token_counts_as_missing() {
    let v = vars(&[
        ("AWS_BEARER_TOKEN_BEDROCK", ""),
        ("ANTHROPIC_API_KEY", SECRET_API_KEY),
    ]);
    let err =
        ProviderSecrets::from_map(ProviderKind::Bedrock, BedrockAuth::Bearer, &v).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("AWS_BEARER_TOKEN_BEDROCK"), "{msg}");
    assert!(!msg.contains("ANTHROPIC_API_KEY"), "{msg}");
    assert_clean(&msg);
    assert_clean(&format!("{err:?}"));
}

#[test]
fn missing_credential_error_is_missing_env_variant() {
    let err = ProviderSecrets::from_map(ProviderKind::Anthropic, BedrockAuth::Sigv4, &vars(&[]))
        .unwrap_err();
    assert!(
        matches!(err, ConfigError::MissingEnv("ANTHROPIC_API_KEY")),
        "{err:?}"
    );
}

#[test]
fn provider_secrets_env_names_are_exposed() {
    assert_eq!(ProviderSecrets::ANTHROPIC_API_KEY, "ANTHROPIC_API_KEY");
    assert_eq!(
        ProviderSecrets::AWS_BEARER_TOKEN_BEDROCK,
        "AWS_BEARER_TOKEN_BEDROCK"
    );
}

#[test]
fn config_debug_never_contains_env_secrets() {
    // The config struct itself must not pick up provider secrets from env.
    let exe = std::env::current_exe().unwrap();
    let out = Command::new(exe)
        .args([
            "config_debug_child",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("ROUND2_CHILD", "1")
        .env("ANTHROPIC_API_KEY", SECRET_API_KEY)
        .env("AWS_BEARER_TOKEN_BEDROCK", SECRET_BEARER)
        .env("AWS_SECRET_ACCESS_KEY", SECRET_AWS)
        .output()
        .unwrap();
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{all}");
    assert!(all.contains("ROUND2-CONFIG-DEBUG"), "{all}");
    assert_clean(&all);
}

#[test]
fn config_debug_child() {
    if std::env::var("ROUND2_CHILD").is_err() {
        return;
    }
    let cfg = parse(&format!("{BEDROCK}auth = \"bearer\"\n{}", String::new()));
    println!("ROUND2-CONFIG-DEBUG {cfg:?}");
    let s = ProviderSecrets::from_env(cfg.model_provider.kind, cfg.model_provider.auth).unwrap();
    println!("ROUND2-SECRETS {s:?}");
}

// ---------------------------------------------------------------- example

#[test]
fn example_price_uses_the_contract_example_numbers() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../agents.example.toml");
    let cfg = Config::load(&path).expect("example config loads");
    let pricing = cfg.platform_pricing();
    assert_eq!(pricing.len(), 1);
    let p = &pricing[0];
    assert_eq!(p.provider, ProviderKind::Anthropic);
    assert_eq!(p.model, "claude-sonnet-5-5");
    assert_eq!(
        [
            p.input_per_mtok_micros,
            p.output_per_mtok_micros,
            p.cache_write_per_mtok_micros,
            p.cache_read_per_mtok_micros
        ],
        [2_000_000, 10_000_000, 2_500_000, 200_000]
    );
    assert_eq!(cfg.model_provider.kind, ProviderKind::Anthropic);
}
