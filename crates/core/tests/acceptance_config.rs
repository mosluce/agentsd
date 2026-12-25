//! Black-box acceptance tests for the agent-tool-loop configuration track
//! (tasks 2.1, 2.2, 2.3).
//!
//! Enum variants are deliberately not named: expected values are obtained by
//! parsing a config that spells them out, so the tests only depend on the
//! TOML contract, the public field names and the validation helpers.

use agents_core::config::Config;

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

/// Returns the error message if the config is rejected either while parsing
/// or by the existing semantic `validate()`.
fn rejection(extra: &str) -> Option<String> {
    let text = full(extra);
    Config::parse(&text).err()
}

fn pricing(provider: &str, model: &str) -> String {
    format!(
        "\n[[pricing]]\nprovider = \"{provider}\"\nmodel = \"{model}\"\n\
         input_per_mtok_micros = 4000000\noutput_per_mtok_micros = 20000000\n\
         cache_write_per_mtok_micros = 5000000\ncache_read_per_mtok_micros = 200000\n"
    )
}

// ---------------------------------------------------------------- [model_provider]

#[test]
fn model_provider_is_required() {
    let missing = format!("{BASE}{}", String::new());
    let err = Config::parse(&missing).unwrap_err();
    assert!(err.contains("model_provider"), "{err}");
    let implicit = parse("");
    let explicit = parse(&format!(
        "[model_provider]\nkind = \"anthropic\"\nmodel = \"claude-opus-5-5\"\nprice.input_per_mtok_micros = 4000000\nprice.output_per_mtok_micros = 20000000\nprice.cache_write_per_mtok_micros = 5000000\nprice.cache_read_per_mtok_micros = 200000\n{}",
        String::new()
    ));
    assert_eq!(implicit.model_provider.kind, explicit.model_provider.kind);
    assert_ne!(
        implicit.model_provider.kind,
        parse("[model_provider]\nkind = \"bedrock\"\nregion = \"us-east-1\"\nmodel = \"claude-sonnet-5\"\nprice.input_per_mtok_micros = 4000000\nprice.output_per_mtok_micros = 20000000\nprice.cache_write_per_mtok_micros = 5000000\nprice.cache_read_per_mtok_micros = 200000\n")
            .model_provider
            .kind
    );
}

#[test]
fn bedrock_with_region_parses_and_auth_defaults_to_sigv4() {
    let cfg = parse(
        "[model_provider]\nkind = \"bedrock\"\nregion = \"us-west-2\"\nmodel = \"claude-sonnet-5\"\nprice.input_per_mtok_micros = 4000000\nprice.output_per_mtok_micros = 20000000\nprice.cache_write_per_mtok_micros = 5000000\nprice.cache_read_per_mtok_micros = 200000\n",
    );
    assert_eq!(cfg.model_provider.region.as_deref(), Some("us-west-2"));
    let sigv4 = parse(
        "[model_provider]\nkind = \"bedrock\"\nregion = \"us-west-2\"\nauth = \"sigv4\"\nmodel = \"claude-sonnet-5\"\nprice.input_per_mtok_micros = 4000000\nprice.output_per_mtok_micros = 20000000\nprice.cache_write_per_mtok_micros = 5000000\nprice.cache_read_per_mtok_micros = 200000\n",
    );
    assert_eq!(cfg.model_provider.auth, sigv4.model_provider.auth);
    let bearer = parse(
        "[model_provider]\nkind = \"bedrock\"\nregion = \"us-west-2\"\nauth = \"bearer\"\nmodel = \"claude-sonnet-5\"\nprice.input_per_mtok_micros = 4000000\nprice.output_per_mtok_micros = 20000000\nprice.cache_write_per_mtok_micros = 5000000\nprice.cache_read_per_mtok_micros = 200000\n",
    );
    assert_ne!(sigv4.model_provider.auth, bearer.model_provider.auth);
}

#[test]
fn bedrock_without_region_is_rejected_with_clear_error() {
    let err = rejection("[model_provider]\nkind = \"bedrock\"\nmodel = \"claude-sonnet-5\"\nprice.input_per_mtok_micros = 4000000\nprice.output_per_mtok_micros = 20000000\nprice.cache_write_per_mtok_micros = 5000000\nprice.cache_read_per_mtok_micros = 200000\n")
        .expect("bedrock without region must be rejected");
    assert!(err.contains("region"), "error should name `region`: {err}");
}

#[test]
fn region_with_anthropic_is_rejected_with_clear_error() {
    let err = rejection("[model_provider]\nkind = \"anthropic\"\nmodel = \"claude-opus-5-5\"\nprice.input_per_mtok_micros = 4000000\nprice.output_per_mtok_micros = 20000000\nprice.cache_write_per_mtok_micros = 5000000\nprice.cache_read_per_mtok_micros = 200000\nregion = \"us-east-1\"\n")
        .expect("region with anthropic must be rejected");
    assert!(err.contains("region"), "error should name `region`: {err}");
}

#[test]
fn unknown_provider_kind_is_rejected() {
    for bad in ["openai", "Anthropic", "BEDROCK", ""] {
        let err = rejection(&format!("[model_provider]\nkind = \"{bad}\"\n"))
            .unwrap_or_else(|| panic!("kind `{bad}` must be rejected"));
        assert!(!err.is_empty());
    }
}

#[test]
fn unknown_auth_is_rejected() {
    for bad in ["oauth", "SigV4", "Bearer"] {
        assert!(
            rejection(&format!(
                "[model_provider]\nkind = \"bedrock\"\nregion = \"us-east-1\"\nauth = \"{bad}\"\nmodel = \"claude-sonnet-5\"\nprice.input_per_mtok_micros = 4000000\nprice.output_per_mtok_micros = 20000000\nprice.cache_write_per_mtok_micros = 5000000\nprice.cache_read_per_mtok_micros = 200000\n"
            ))
            .is_some(),
            "auth `{bad}` must be rejected"
        );
    }
}

#[test]
fn model_provider_rejects_unknown_fields() {
    let err = rejection("[model_provider]\nkind = \"anthropic\"\nmodel = \"claude-opus-5-5\"\nprice.input_per_mtok_micros = 4000000\nprice.output_per_mtok_micros = 20000000\nprice.cache_write_per_mtok_micros = 5000000\nprice.cache_read_per_mtok_micros = 200000\napi_key = \"sk-ant-secret\"\n")
        .expect("unknown field must be rejected (deny_unknown_fields)");
    assert!(
        err.contains("api_key"),
        "error should name the field: {err}"
    );
}

#[test]
fn model_provider_table_without_kind_is_rejected() {
    // Once the table is written, `kind` is the one thing it must say.
    assert!(rejection("[model_provider]\nregion = \"us-east-1\"\n").is_some());
}

// ---------------------------------------------------------------- [model_provider.price]

const PRICE: &str = "price.input_per_mtok_micros = 4000000\nprice.output_per_mtok_micros = 20000000\n\
     price.cache_write_per_mtok_micros = 5000000\nprice.cache_read_per_mtok_micros = 200000\n";

fn provider_with(model_and_price: &str) -> String {
    format!("[model_provider]\nkind = \"anthropic\"\n{model_and_price}")
}

#[test]
fn platform_price_parses_all_fields() {
    let cfg = parse(&provider_with(
        "model = \"claude-haiku-5-5\"\nprice.input_per_mtok_micros = 1\n\
         price.output_per_mtok_micros = 2\nprice.cache_write_per_mtok_micros = 3\n\
         price.cache_read_per_mtok_micros = 18446744073709551615\n",
    ));
    let pricing = cfg.platform_pricing();
    assert_eq!(pricing.len(), 1);
    let p = &pricing[0];
    assert_eq!(p.model, "claude-haiku-5-5");
    assert_eq!(p.input_per_mtok_micros, 1);
    assert_eq!(p.output_per_mtok_micros, 2);
    assert_eq!(p.cache_write_per_mtok_micros, 3);
    assert_eq!(p.cache_read_per_mtok_micros, u64::MAX);
    assert_eq!(cfg.platform_model().model, "claude-haiku-5-5");
}

#[test]
fn model_and_price_are_required() {
    assert!(rejection(&provider_with(PRICE)).is_some(), "missing model");
    assert!(
        rejection(&provider_with("model = \"claude-opus-5-5\"\n")).is_some(),
        "missing price"
    );
}

#[test]
fn price_missing_field_is_rejected() {
    let err = rejection(&provider_with(
        "model = \"claude-opus-5-5\"\nprice.input_per_mtok_micros = 1\n\
         price.output_per_mtok_micros = 2\nprice.cache_write_per_mtok_micros = 3\n",
    ))
    .expect("missing cache_read_per_mtok_micros must be rejected");
    assert!(err.contains("cache_read_per_mtok_micros"), "{err}");
}

#[test]
fn price_negative_or_fractional_price_is_rejected() {
    for bad in ["-1", "1.5", "\"100\""] {
        assert!(
            rejection(&provider_with(&format!(
                "model = \"claude-opus-5-5\"\nprice.input_per_mtok_micros = {bad}\n\
                 price.output_per_mtok_micros = 2\nprice.cache_write_per_mtok_micros = 3\n\
                 price.cache_read_per_mtok_micros = 4\n"
            )))
            .is_some(),
            "price `{bad}` must be rejected"
        );
    }
}

#[test]
fn price_unknown_field_is_rejected() {
    let err = rejection(&provider_with(&format!(
        "model = \"claude-opus-5-5\"\n{PRICE}price.currency = \"USD\"\n"
    )))
    .expect("unknown price field must be rejected");
    assert!(err.contains("currency"), "{err}");
}

#[test]
fn the_pricing_array_is_rejected_whatever_it_holds() {
    for (provider, model) in [
        ("anthropic", "claude-opus-5-5"),
        ("bedrock", "claude-opus-5-5"),
        ("openai", "gpt-6.1-sol"),
        ("azure", "gpt"),
    ] {
        let err = rejection(&pricing(provider, model)).expect("[[pricing]] must be rejected");
        assert!(err.contains("model_provider.price"), "{err}");
    }
}

// ---------------------------------------------------------------- [limits]

#[test]
fn new_limits_have_defaults() {
    let cfg = parse("");
    assert_eq!(cfg.limits.max_model_calls as u64, 50);
    assert_eq!(cfg.limits.tool_result_max_bytes as u64, 102_400);
    // Existing limits keep their defaults when only new ones are set.
    let cfg = parse("[limits]\nmax_model_calls = 7\n");
    assert_eq!(cfg.limits.max_model_calls as u64, 7);
    assert_eq!(cfg.limits.tool_result_max_bytes as u64, 102_400);
    assert_eq!(cfg.limits.max_concurrent_runs, 2);
    assert_eq!(cfg.limits.run_timeout_secs, 600);
}

#[test]
fn new_limits_parse_and_reject_invalid_values() {
    let cfg = parse("[limits]\nmax_model_calls = 3\ntool_result_max_bytes = 4096\n");
    assert_eq!(cfg.limits.max_model_calls as u64, 3);
    assert_eq!(cfg.limits.tool_result_max_bytes as u64, 4096);
    assert!(rejection("[limits]\nmax_model_calls = -1\n").is_some());
    assert!(rejection("[limits]\ntool_result_max_bytes = \"big\"\n").is_some());
    assert!(rejection("[limits]\nmax_model_cals = 3\n").is_some());
}

// ---------------------------------------------------------------- example + docs

fn repo_file(rel: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

#[test]
fn example_contains_no_secrets_and_flags_example_prices() {
    let text = repo_file("agents.example.toml");
    for secret_key in [
        "ANTHROPIC_API_KEY =",
        "api_key = \"sk-ant",
        "AWS_SECRET_ACCESS_KEY",
    ] {
        assert!(
            !text.contains(secret_key),
            "example must not hold `{secret_key}`"
        );
    }
    assert!(
        text.contains("[model_provider]") && text.contains("[model_provider.price]"),
        "example must show [model_provider] and [model_provider.price]"
    );
}

#[test]
fn configuration_docs_cover_new_fields_and_secrets() {
    let doc = repo_file("docs/configuration.md");
    for needle in [
        "model_provider",
        "kind",
        "region",
        "auth",
        "sigv4",
        "bearer",
        "pricing",
        "input_per_mtok_micros",
        "output_per_mtok_micros",
        "cache_write_per_mtok_micros",
        "cache_read_per_mtok_micros",
        "max_model_calls",
        "tool_result_max_bytes",
        "effort",
        "network",
        "egress",
        "xhigh",
        "ANTHROPIC_API_KEY",
        "AWS_BEARER_TOKEN_BEDROCK",
    ] {
        assert!(
            doc.contains(needle),
            "docs/configuration.md lacks `{needle}`"
        );
    }
    assert!(doc.contains("AWS"), "docs should mention AWS credentials");
}
