//! Multi-tenancy wave 4 acceptance (independent tester), tasks 2.1 / 2.2:
//! the configuration file holds platform settings only.
//!
//! - `[[agent]]` and `[discord]` are rejected in every TOML spelling (array
//!   of tables, single table, dotted keys, inline table, empty block), the
//!   error names the block and points to the web console, and no value of
//!   the file is ever echoed;
//! - startup secrets: `DISCORD_CLIENT_SECRET` is required exactly when
//!   `[console]` is configured, errors name only the missing variable, and
//!   `DISCORD_BOT_TOKEN` is neither required nor read;
//! - `agents.example.toml` parses and contains no removed block.

use std::collections::HashMap;
use std::path::Path;

use agents_core::config::{Config, ConfigError, Secrets};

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

const CONSOLE: &str = "\n[console]\nclient_id = \"424242\"\n";

/// Values that must never appear in an error.
const LEAKS: &[&str] = &[
    "MT4-SECRET-TOKEN",
    "MT4-SECRET-GUILD",
    "MT4-SECRET-INSTR",
    "MT4-SECRET-ADMIN",
    "mt4-slug",
];

fn assert_no_leak(err: &str) {
    for v in LEAKS {
        assert!(!err.contains(v), "value `{v}` echoed in: {err}");
    }
}

fn rejected(text: &str) -> String {
    let err = Config::parse(text).expect_err("must be rejected");
    assert_no_leak(&err);
    assert!(err.contains("web console"), "points to the console: {err}");
    err
}

// ------------------------------------------------------------------ 2.1

#[test]
fn agent_array_of_tables_is_rejected_naming_the_block() {
    let err = rejected(&format!(
        "{BASE}\n[[agent]]\nid = \"mt4-slug\"\nname = \"x\"\ninstructions = \"MT4-SECRET-INSTR\"\n\
         \n[[agent]]\nid = \"mt4-slug-2\"\nname = \"y\"\ninstructions = \"MT4-SECRET-INSTR\"\n"
    ));
    assert!(err.contains("[[agent]]"), "{err}");
    assert!(!err.contains("[discord]"), "only the present block: {err}");
}

#[test]
fn discord_block_with_a_token_is_rejected_without_echoing_it() {
    let err = rejected(&format!(
        "{BASE}\n[discord]\ntoken = \"MT4-SECRET-TOKEN\"\nallowed_guilds = [\"MT4-SECRET-GUILD\"]\n\
         admin_user_ids = [\"MT4-SECRET-ADMIN\"]\n"
    ));
    assert!(err.contains("[discord]"), "{err}");
    assert!(!err.contains("[[agent]]"), "only the present block: {err}");
}

#[test]
fn empty_old_blocks_are_rejected_too() {
    let err = rejected(&format!("{BASE}\n[discord]\n"));
    assert!(err.contains("[discord]"), "{err}");
    let err = rejected(&format!("{BASE}\n[[agent]]\n"));
    assert!(err.contains("[[agent]]"), "{err}");
}

#[test]
fn other_toml_spellings_of_the_old_blocks_are_rejected() {
    // A single `[agent]` table, dotted keys and inline tables are the same
    // TOML structure and must not slip through.
    for (text, block) in [
        (
            format!("{BASE}\n[agent]\nid = \"mt4-slug\"\ninstructions = \"MT4-SECRET-INSTR\"\n"),
            "[[agent]]",
        ),
        (
            format!("discord.token = \"MT4-SECRET-TOKEN\"\n{BASE}"),
            "[discord]",
        ),
        (
            format!("discord = {{ allowed_guilds = [\"MT4-SECRET-GUILD\"] }}\n{BASE}"),
            "[discord]",
        ),
        (
            format!(
                "agent = [{{ id = \"mt4-slug\", instructions = \"MT4-SECRET-INSTR\" }}]\n{BASE}"
            ),
            "[[agent]]",
        ),
    ] {
        let err = rejected(&text);
        assert!(err.contains(block), "{block} not named: {err}");
    }
}

#[test]
fn both_old_blocks_are_reported_at_once() {
    let err = rejected(&format!(
        "{BASE}\n[discord]\ntoken = \"MT4-SECRET-TOKEN\"\n\n[[agent]]\nid = \"mt4-slug\"\n\
         instructions = \"MT4-SECRET-INSTR\"\n"
    ));
    assert!(
        err.contains("[discord]") && err.contains("[[agent]]"),
        "{err}"
    );
}

#[test]
fn old_blocks_are_rejected_by_load_with_the_file_named_and_no_values() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agents.toml");
    std::fs::write(
        &path,
        format!("{BASE}\n[discord]\ntoken = \"MT4-SECRET-TOKEN\"\n"),
    )
    .unwrap();
    let err = Config::load(&path).unwrap_err();
    assert!(matches!(err, ConfigError::Parse { .. }), "{err:?}");
    let text = err.to_string();
    assert!(text.contains("agents.toml"), "{text}");
    assert!(
        text.contains("[discord]") && text.contains("web console"),
        "{text}"
    );
    assert_no_leak(&text);
    assert_no_leak(&format!("{err:?}"));
}

#[test]
fn a_config_without_agents_or_discord_is_valid() {
    let cfg = Config::parse(BASE).unwrap();
    assert!(cfg.console.is_none());
    let cfg = Config::parse(&format!("{BASE}{CONSOLE}")).unwrap();
    assert_eq!(cfg.console.unwrap().client_id, "424242");
}

#[test]
fn the_price_table_covers_only_the_platform_model() {
    // The platform meters with one entry: the platform model's.
    let cfg = Config::parse(BASE).unwrap();
    assert_eq!(cfg.platform_pricing().len(), 1);
}

#[test]
fn a_key_named_like_the_old_blocks_inside_another_table_is_not_rejected() {
    // Only top-level blocks are console-managed; this one is simply an
    // unknown field of [server] and must be reported as such.
    let err = Config::parse(&format!(
        "{BASE}\n[server]\nlisten = \"127.0.0.1:8080\"\ndiscord = \"MT4-SECRET-TOKEN\"\n"
    ))
    .unwrap_err();
    assert!(err.contains("discord"), "{err}");
    assert_no_leak(&err);
}

// ------------------------------------------------------------------ 2.2

fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

const MASTER: &str = "QUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUE=";

#[test]
fn console_requires_the_client_secret_and_names_only_the_variable() {
    let cfg = Config::parse(&format!("{BASE}{CONSOLE}")).unwrap();
    let vars = env(&[
        ("AGENTS_MASTER_KEY", MASTER),
        ("AGENTS_LINK_SIGNING_KEY", "MT4-SECRET-ADMIN"),
        ("DISCORD_BOT_TOKEN", "MT4-SECRET-TOKEN"),
    ]);
    let err = Secrets::from_map(&cfg, &vars).unwrap_err();
    let text = err.to_string();
    assert!(text.contains("DISCORD_CLIENT_SECRET"), "{text}");
    assert!(!text.contains("DISCORD_BOT_TOKEN"), "{text}");
    assert_no_leak(&text);
    assert!(matches!(
        err,
        ConfigError::MissingEnv("DISCORD_CLIENT_SECRET")
    ));
}

#[test]
fn console_secret_is_used_when_present_and_bot_token_is_not_needed() {
    let cfg = Config::parse(&format!("{BASE}{CONSOLE}")).unwrap();
    let vars = env(&[
        ("AGENTS_MASTER_KEY", MASTER),
        ("AGENTS_LINK_SIGNING_KEY", "link"),
        ("DISCORD_CLIENT_SECRET", "MT4-SECRET-TOKEN"),
    ]);
    let s = Secrets::from_map(&cfg, &vars).unwrap();
    assert_eq!(s.discord_client_secret.as_deref(), Some("MT4-SECRET-TOKEN"));
    assert_no_leak(&format!("{s:?}"));
    assert!(!format!("{s:?}").to_lowercase().contains("bot_token"));
}

#[test]
fn without_console_no_discord_variable_is_required() {
    let cfg = Config::parse(BASE).unwrap();
    let s = Secrets::from_map(
        &cfg,
        &env(&[
            ("AGENTS_MASTER_KEY", MASTER),
            ("AGENTS_LINK_SIGNING_KEY", "link"),
        ]),
    )
    .unwrap();
    assert!(s.discord_client_secret.is_none());
}

#[test]
fn empty_client_secret_counts_as_missing() {
    let cfg = Config::parse(&format!("{BASE}{CONSOLE}")).unwrap();
    let err = Secrets::from_map(
        &cfg,
        &env(&[
            ("AGENTS_MASTER_KEY", MASTER),
            ("AGENTS_LINK_SIGNING_KEY", "link"),
            ("DISCORD_CLIENT_SECRET", ""),
        ]),
    )
    .unwrap_err();
    assert!(err.to_string().contains("DISCORD_CLIENT_SECRET"), "{err}");
}

// ------------------------------------------------------------ example file

fn repo_file(rel: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(rel)
}

#[test]
fn example_config_parses_and_has_no_removed_blocks() {
    let path = repo_file("agents.example.toml");
    let text = std::fs::read_to_string(&path).unwrap();
    let cfg = Config::parse(&text).expect("agents.example.toml must parse");
    assert!(cfg.console.is_some(), "the example enables the console");
    // The bot token variable is only the shared bot's (shared-discord-bot D8)
    // and is only ever mentioned in comments.
    assert!(
        text.lines()
            .filter(|l| l.contains("DISCORD_BOT_TOKEN"))
            .all(|l| l.trim_start().starts_with('#'))
    );
    // No uncommented old block.
    for line in text.lines().map(str::trim) {
        if line.starts_with('#') {
            continue;
        }
        assert!(
            !line.starts_with("[[agent]]") && !line.starts_with("[discord]"),
            "{line}"
        );
    }
    // Loading it from disk works as well (relative data_dir resolution).
    let loaded = Config::load(&path).unwrap();
    assert!(loaded.data_dir.is_absolute());
}
