//! Black-box acceptance tests for `ProviderSecrets::from_env` (spec
//! model-provider「缺少 provider 憑證」, 「模型憑證不離開平台」).
//!
//! `from_env` reads the process environment and mutating it in-process needs
//! `unsafe` (edition 2024), so each case re-runs this test binary as a child
//! process with a controlled environment. The child test (`child_probe`) is a
//! no-op unless `ACCEPTANCE_PROBE` is set; it prints `OK <debug>` or
//! `ERR <display>` and the parent asserts on that line.

use std::process::Command;

use agents_core::config::{Config, ProviderSecrets};

const SECRET_API_KEY: &str = "sk-ant-api03-ACCEPTANCE-SECRET-1111";
const SECRET_BEARER: &str = "ABSKacceptance-bearer-SECRET-2222";

const BASE: &str = r#"
data_dir = "/var/lib/agents"
public_url = "https://agents.example.com"
[runtime_image]
image = "x:1"
"#;

fn provider_section(probe: &str) -> &'static str {
    match probe {
        "anthropic" => {
            "[model_provider]\nkind = \"anthropic\"\nmodel = \"claude-opus-5-5\"\nprice.input_per_mtok_micros = 4000000\nprice.output_per_mtok_micros = 20000000\nprice.cache_write_per_mtok_micros = 5000000\nprice.cache_read_per_mtok_micros = 200000\n"
        }
        "bedrock-sigv4" => {
            "[model_provider]\nkind = \"bedrock\"\nregion = \"us-east-1\"\nmodel = \"claude-sonnet-5\"\nprice.input_per_mtok_micros = 4000000\nprice.output_per_mtok_micros = 20000000\nprice.cache_write_per_mtok_micros = 5000000\nprice.cache_read_per_mtok_micros = 200000\n"
        }
        "bedrock-bearer" => {
            "[model_provider]\nkind = \"bedrock\"\nregion = \"us-east-1\"\nauth = \"bearer\"\nmodel = \"claude-sonnet-5\"\nprice.input_per_mtok_micros = 4000000\nprice.output_per_mtok_micros = 20000000\nprice.cache_write_per_mtok_micros = 5000000\nprice.cache_read_per_mtok_micros = 200000\n"
        }
        other => panic!("unknown probe {other}"),
    }
}

#[test]
fn child_probe() {
    let Ok(probe) = std::env::var("ACCEPTANCE_PROBE") else {
        return;
    };
    let cfg = Config::parse(&format!("{BASE}{}", provider_section(&probe))).unwrap();
    let mp = &cfg.model_provider;
    match ProviderSecrets::from_env(mp.kind, mp.auth) {
        Ok(s) => println!("PROBE-RESULT OK {s:?}"),
        Err(e) => println!("PROBE-RESULT ERR {e}"),
    }
}

/// Run `child_probe` with only `vars` in the environment; returns the result
/// line and the full child output (stdout + stderr).
fn run_probe(probe: &str, vars: &[(&str, &str)]) -> (String, String) {
    let exe = std::env::current_exe().unwrap();
    let mut cmd = Command::new(exe);
    cmd.args(["child_probe", "--exact", "--nocapture", "--test-threads=1"])
        .env_clear()
        .env("ACCEPTANCE_PROBE", probe);
    for (k, v) in vars {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn child test");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let all = format!("{stdout}{}", String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "child failed:\n{all}");
    let line = stdout
        .lines()
        // libtest may print `test child_probe ... ` on the same line first.
        .find_map(|l| l.split_once("PROBE-RESULT ").map(|(_, r)| r.to_owned()))
        .unwrap_or_else(|| panic!("no result line:\n{all}"));
    (line, all)
}

fn assert_no_secrets(output: &str) {
    for s in [SECRET_API_KEY, SECRET_BEARER, "wJalrXUtnFEMI-SECRET"] {
        assert!(!output.contains(s), "secret leaked in output:\n{output}");
    }
}

#[test]
fn anthropic_requires_api_key() {
    let (line, all) = run_probe("anthropic", &[("AWS_BEARER_TOKEN_BEDROCK", SECRET_BEARER)]);
    assert!(line.starts_with("ERR"), "{line}");
    assert!(
        line.contains("ANTHROPIC_API_KEY"),
        "error must name the key: {line}"
    );
    assert_no_secrets(&all);
}

#[test]
fn anthropic_with_api_key_succeeds_and_debug_is_redacted() {
    let (line, all) = run_probe("anthropic", &[("ANTHROPIC_API_KEY", SECRET_API_KEY)]);
    assert!(line.starts_with("OK"), "{line}");
    assert_no_secrets(&all);
}

#[test]
fn anthropic_empty_api_key_counts_as_missing() {
    let (line, _) = run_probe("anthropic", &[("ANTHROPIC_API_KEY", "")]);
    assert!(line.starts_with("ERR"), "{line}");
    assert!(line.contains("ANTHROPIC_API_KEY"), "{line}");
}

#[test]
fn bedrock_bearer_requires_bearer_token() {
    let (line, all) = run_probe(
        "bedrock-bearer",
        &[
            ("ANTHROPIC_API_KEY", SECRET_API_KEY),
            ("AWS_ACCESS_KEY_ID", "AKIAACCEPTANCE"),
            ("AWS_SECRET_ACCESS_KEY", "wJalrXUtnFEMI-SECRET"),
        ],
    );
    assert!(line.starts_with("ERR"), "{line}");
    assert!(line.contains("AWS_BEARER_TOKEN_BEDROCK"), "{line}");
    assert_no_secrets(&all);
}

#[test]
fn bedrock_bearer_with_token_succeeds_and_debug_is_redacted() {
    let (line, all) = run_probe(
        "bedrock-bearer",
        &[("AWS_BEARER_TOKEN_BEDROCK", SECRET_BEARER)],
    );
    assert!(line.starts_with("OK"), "{line}");
    assert_no_secrets(&all);
}

#[test]
fn bedrock_bearer_does_not_require_anthropic_key() {
    let (line, _) = run_probe(
        "bedrock-bearer",
        &[("AWS_BEARER_TOKEN_BEDROCK", SECRET_BEARER)],
    );
    assert!(!line.contains("ANTHROPIC_API_KEY"), "{line}");
}

#[test]
fn bedrock_sigv4_needs_nothing_from_env() {
    let (line, all) = run_probe("bedrock-sigv4", &[]);
    assert!(line.starts_with("OK"), "{line}");
    assert_no_secrets(&all);
}

#[test]
fn bedrock_sigv4_ignores_other_provider_secrets_without_leaking() {
    let (line, all) = run_probe(
        "bedrock-sigv4",
        &[
            ("ANTHROPIC_API_KEY", SECRET_API_KEY),
            ("AWS_BEARER_TOKEN_BEDROCK", SECRET_BEARER),
            ("AWS_SECRET_ACCESS_KEY", "wJalrXUtnFEMI-SECRET"),
        ],
    );
    assert!(line.starts_with("OK"), "{line}");
    assert_no_secrets(&all);
}

#[test]
fn provider_secrets_type_implements_debug() {
    // Compile-time contract: ProviderSecrets implements Debug (redacted).
    fn assert_debug<T: std::fmt::Debug>() {}
    assert_debug::<ProviderSecrets>();
}
