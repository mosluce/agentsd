//! gvisor-sandbox track A acceptance (independent tester, round 1):
//! the `[sandbox]` table of the platform configuration (task 1.1).
//!
//! - `runtime` defaults to `runsc` (secure default), `runc` is the only
//!   other accepted value; everything else is a config error that names the
//!   key and never echoes unrelated values (secrets, paths, ids);
//! - `orphan_sweep_secs` defaults to 300 and is accepted only in 60..=600;
//! - the shipped `agents.example.toml` parses and documents `runc` for
//!   macOS / OrbStack.

use std::path::Path;

use agents_core::config::{Config, ContainerRuntime};

/// Values elsewhere in the file that must never leak into an error about
/// the `[sandbox]` table.
const CLIENT_ID: &str = "GV1-UNRELATED-CLIENT-ID-918273";
const DATA_DIR: &str = "/srv/gv1-unrelated-data-dir-5521";
const IMAGE: &str = "registry.example.com/gv1-unrelated-image:7.7.7";
const SUPPORT: &str = "https://support.example.com/gv1-unrelated-support";

fn base() -> String {
    format!(
        r#"
data_dir = "{DATA_DIR}"
public_url = "https://agents.example.com"

[runtime_image]
image = "{IMAGE}"

[console]
client_id = "{CLIENT_ID}"
support_url = "{SUPPORT}"

[model_provider]
kind = "anthropic"
model = "claude-opus-5-5"
[model_provider.price]
input_per_mtok_micros = 4000000
output_per_mtok_micros = 20000000
cache_write_per_mtok_micros = 5000000
cache_read_per_mtok_micros = 200000
"#
    )
}

fn with_sandbox(body: &str) -> String {
    format!("{}\n[sandbox]\n{body}\n", base())
}

fn assert_no_unrelated(err: &str) {
    for v in [CLIENT_ID, DATA_DIR, IMAGE, SUPPORT, "gv1-unrelated"] {
        assert!(
            !err.contains(v),
            "error echoes an unrelated value {v}: {err}"
        );
    }
}

#[test]
fn runtime_defaults_to_gvisor_without_a_sandbox_table() {
    let cfg = Config::parse(&base()).unwrap();
    assert_eq!(cfg.sandbox.runtime, ContainerRuntime::Runsc);
    assert!(cfg.sandbox.runtime.is_isolated());
    assert_eq!(cfg.sandbox.runtime.as_str(), "runsc");
    assert_eq!(cfg.sandbox.orphan_sweep_secs, 300);
}

#[test]
fn empty_sandbox_table_uses_defaults() {
    let cfg = Config::parse(&with_sandbox("")).unwrap();
    assert_eq!(cfg.sandbox.runtime, ContainerRuntime::Runsc);
    assert_eq!(cfg.sandbox.orphan_sweep_secs, 300);
}

#[test]
fn setting_only_the_sweep_keeps_the_gvisor_default() {
    let cfg = Config::parse(&with_sandbox("orphan_sweep_secs = 120")).unwrap();
    assert_eq!(cfg.sandbox.runtime, ContainerRuntime::Runsc);
    assert_eq!(cfg.sandbox.orphan_sweep_secs, 120);
}

#[test]
fn runsc_and_runc_are_accepted() {
    let cfg = Config::parse(&with_sandbox("runtime = \"runsc\"")).unwrap();
    assert_eq!(cfg.sandbox.runtime, ContainerRuntime::Runsc);
    let cfg = Config::parse(&with_sandbox("runtime = \"runc\"")).unwrap();
    assert_eq!(cfg.sandbox.runtime, ContainerRuntime::Runc);
    assert!(!cfg.sandbox.runtime.is_isolated());
    assert_eq!(cfg.sandbox.runtime.as_str(), "runc");
    assert_eq!(cfg.sandbox.runtime.to_string(), "runc");
}

#[test]
fn other_runtime_values_are_errors_naming_the_key() {
    for bad in [
        "\"kata\"",
        "\"\"",
        "\"gvisor\"",
        "\"RUNSC\"",
        "\"Runc\"",
        "\" runsc\"",
        "\"runsc \"",
        "\"io.containerd.runsc.v1\"",
        "\"runsc-debug\"",
        "\"crun\"",
        "\"youki\"",
        "true",
        "1",
        "[\"runsc\"]",
        "{ name = \"runsc\" }",
    ] {
        let err = Config::parse(&with_sandbox(&format!("runtime = {bad}")))
            .expect_err(&format!("runtime = {bad} must be rejected"));
        assert!(err.contains("runtime"), "runtime = {bad}: {err}");
        assert_no_unrelated(&err);
    }
}

#[test]
fn runtime_error_through_load_names_the_key_not_other_values() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agents.toml");
    std::fs::write(&path, with_sandbox("runtime = \"lxc\"")).unwrap();
    let err = Config::load(&path).unwrap_err().to_string();
    assert!(err.contains("runtime"), "{err}");
    assert_no_unrelated(&err);
}

#[test]
fn unknown_sandbox_keys_are_rejected() {
    // A typo must not silently leave the default in place.
    for typo in [
        "runtme = \"runc\"",
        "runtime_name = \"runc\"",
        "fallback = \"runc\"",
    ] {
        let err = Config::parse(&with_sandbox(typo)).expect_err(typo);
        assert_no_unrelated(&err);
    }
}

#[test]
fn orphan_sweep_secs_bounds() {
    for ok in [60u64, 61, 300, 599, 600] {
        let cfg = Config::parse(&with_sandbox(&format!("orphan_sweep_secs = {ok}"))).unwrap();
        assert_eq!(cfg.sandbox.orphan_sweep_secs, ok);
    }
    for bad in [
        "0", "1", "59", "601", "86400", "-60", "300.0", "\"300\"", "true",
    ] {
        let err = Config::parse(&with_sandbox(&format!("orphan_sweep_secs = {bad}")))
            .expect_err(&format!("orphan_sweep_secs = {bad} must be rejected"));
        assert!(
            err.contains("orphan_sweep_secs"),
            "orphan_sweep_secs = {bad}: {err}"
        );
        assert_no_unrelated(&err);
    }
}

#[test]
fn both_keys_together() {
    let cfg = Config::parse(&with_sandbox("runtime = \"runc\"\norphan_sweep_secs = 600")).unwrap();
    assert_eq!(cfg.sandbox.runtime, ContainerRuntime::Runc);
    assert_eq!(cfg.sandbox.orphan_sweep_secs, 600);
}

#[test]
fn example_config_parses_and_documents_runc_for_macos() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../agents.example.toml");
    let text = std::fs::read_to_string(&path).unwrap();
    let cfg = Config::parse(&text).unwrap();
    // The example must not silently downgrade production to runc.
    assert_eq!(cfg.sandbox.runtime, ContainerRuntime::Runsc);
    assert!(text.contains("[sandbox]"), "example has a [sandbox] table");
    assert!(text.contains("runtime = \"runc\""), "example mentions runc");
    let lower = text.to_lowercase();
    assert!(
        lower.contains("macos") || lower.contains("orbstack"),
        "example explains that macOS / OrbStack development uses runc"
    );
}

#[test]
fn configuration_docs_describe_the_sandbox_table() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/configuration.md");
    let text = std::fs::read_to_string(&path).unwrap();
    for needle in ["[sandbox]", "runtime", "runsc", "runc", "orphan_sweep_secs"] {
        assert!(
            text.contains(needle),
            "docs/configuration.md lacks {needle}"
        );
    }
}
