//! Wave-3 acceptance (independent tester): the `agentsd` binary.
//!
//! - tasks 2.1 / 2.2: `agentsd run` refuses to start, naming the problem,
//!   for a removed `runtime` field, a missing `[model_provider]` and missing
//!   provider credentials; nothing is created and no secret value is ever
//!   echoed (also not in logs of a successful start). Since multi-tenancy
//!   4.4 unknown models and missing prices no longer stop the start (they
//!   are checked at run time);
//! - task 9.3: `agentsd usage`;
//! - the removed `agentsd login` subcommand, example config and docs.

mod acc3;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use acc3::*;
use agents_core::RunId;
use agents_store::{Store, UsageRecord};

/// Every variable the platform could read a secret from.
const SECRET_VARS: &[&str] = &[
    "AGENTS_CONFIG",
    "DISCORD_BOT_TOKEN",
    "AGENTS_MASTER_KEY",
    "AGENTS_LINK_SIGNING_KEY",
    "GOOGLE_CLIENT_SECRET",
    "ANTHROPIC_API_KEY",
    "AWS_BEARER_TOKEN_BEDROCK",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_PROFILE",
    "AWS_REGION",
    "AWS_DEFAULT_REGION",
];

fn command(config: &Path, args: &[&str], env: &[(&str, &str)]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentsd"));
    cmd.arg("--config").arg(config).args(args);
    for k in SECRET_VARS {
        cmd.env_remove(k);
    }
    // No ~/.aws of the developer, no instance metadata service.
    cmd.env("AWS_CONFIG_FILE", "/nonexistent/acc3-aws-config")
        .env("AWS_SHARED_CREDENTIALS_FILE", "/nonexistent/acc3-aws-creds")
        .env("AWS_EC2_METADATA_DISABLED", "true")
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "debug");
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd
}

fn agentsd(config: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    command(config, args, env).output().unwrap()
}

fn all_output(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn platform_env() -> Vec<(&'static str, &'static str)> {
    vec![
        ("DISCORD_CLIENT_SECRET", SECRET_DISCORD),
        ("AGENTS_MASTER_KEY", MASTER_KEY),
        ("AGENTS_LINK_SIGNING_KEY", SECRET_LINK),
    ]
}

fn with_api_key() -> Vec<(&'static str, &'static str)> {
    let mut env = platform_env();
    env.push(("ANTHROPIC_API_KEY", SECRET_API_KEY));
    env
}

fn assert_no_secrets(s: &str) {
    for secret in all_secrets() {
        assert!(!s.contains(secret), "secret `{secret}` leaked:\n{s}");
    }
}

/// Writes the config (data dir `<tmp>/data`), runs `agentsd run`, and checks
/// that it refused to start without creating anything or leaking secrets.
fn refused(config_text: &str, env: &[(&str, &str)]) -> String {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agents.toml");
    let data = dir.path().join("data");
    std::fs::write(
        &path,
        config_text.replace("{data_dir}", &data.display().to_string()),
    )
    .unwrap();
    let out = agentsd(&path, &["run"], env);
    let s = all_output(&out);
    assert!(!out.status.success(), "must refuse to start:\n{s}");
    assert!(
        !data.exists(),
        "nothing may be created before refusing:\n{s}"
    );
    assert_no_secrets(&s);
    s
}

fn cfg(extra: &str, agents: &str) -> String {
    config_text(Path::new("{data_dir}"), "", extra, agents)
}

fn anthropic_to(t: &str, provider_table: &str) -> String {
    t.replace("[model_provider]\nkind = \"anthropic\"\n", provider_table)
}

// ------------------------------------------------------------------- 2.1

#[test]
fn old_agent_block_is_refused_pointing_to_the_console() {
    // Multi-tenancy 2.1: agents are managed in the web console.
    let t = format!(
        "{}{}",
        cfg("", ""),
        agent(
            "legacy-bot",
            &format!("instructions_extra = \"{SECRET_LINK}\"")
        )
    );
    let s = refused(&t, &with_api_key());
    assert!(s.contains("[[agent]]") && s.contains("web console"), "{s}");
    assert!(!s.contains("legacy-bot"), "values are never echoed: {s}");
}

#[test]
fn old_discord_block_is_refused_pointing_to_the_console() {
    let t = format!(
        "{}\n[discord]\nallowed_guilds = [\"{SECRET_DISCORD}\"]\n",
        cfg("", "")
    );
    let s = refused(&t, &with_api_key());
    assert!(s.contains("[discord]") && s.contains("web console"), "{s}");
}

#[test]
fn missing_model_provider_table_is_refused() {
    let t = cfg("", &agent("ops", ""));
    let start = t.find("[model_provider]").expect("fixture has the table");
    let price_end = start
        + t[start..]
            .find("cache_read_per_mtok_micros")
            .expect("price lines");
    let end = price_end + t[price_end..].find('\n').unwrap() + 1;
    let t = format!("{}{}", &t[..start], &t[end..]);
    assert!(!t.contains("[model_provider]"));
    let s = refused(&t, &with_api_key());
    assert!(s.contains("model_provider"), "{s}");
}

// ------------------------------------------------------------------- 2.2

#[test]
fn console_without_its_client_secret_is_refused_naming_only_the_variable() {
    let t = format!("{}\n[console]\nclient_id = \"123\"\n", cfg("", ""));
    let env: Vec<_> = with_api_key()
        .into_iter()
        .filter(|(k, _)| *k != "DISCORD_CLIENT_SECRET")
        .collect();
    let s = refused(&t, &env);
    assert!(s.contains("DISCORD_CLIENT_SECRET"), "{s}");
}

#[test]
fn discord_bot_token_is_not_required() {
    // Only the variables `agentsd run` needs: no DISCORD_BOT_TOKEN. The
    // start fails later only because the model key is missing.
    let env: Vec<_> = platform_env()
        .into_iter()
        .filter(|(k, _)| *k != "DISCORD_CLIENT_SECRET")
        .collect();
    let s = refused(&cfg("", ""), &env);
    assert!(s.contains("ANTHROPIC_API_KEY"), "{s}");
    assert!(!s.contains("DISCORD_BOT_TOKEN"), "{s}");
}

#[test]
fn missing_anthropic_api_key_is_refused_naming_the_variable() {
    let mut env = platform_env();
    // Unrelated secrets in the environment must not be echoed either.
    env.extend([
        ("AWS_ACCESS_KEY_ID", SECRET_AWS_ID),
        ("AWS_SECRET_ACCESS_KEY", SECRET_AWS_KEY),
        ("AWS_BEARER_TOKEN_BEDROCK", SECRET_BEDROCK_BEARER),
        ("GOOGLE_CLIENT_SECRET", SECRET_GOOGLE),
    ]);
    let s = refused(&cfg("", &agent("ops", "")), &env);
    assert!(s.contains("ANTHROPIC_API_KEY"), "{s}");
}

#[test]
fn empty_anthropic_api_key_counts_as_missing() {
    let mut env = platform_env();
    env.push(("ANTHROPIC_API_KEY", ""));
    let s = refused(&cfg("", &agent("ops", "")), &env);
    assert!(s.contains("ANTHROPIC_API_KEY"), "{s}");
}

fn bedrock_cfg(auth: &str) -> String {
    let t = cfg("", &agent("ops", ""));
    anthropic_to(
        &t,
        &format!("[model_provider]\nkind = \"bedrock\"\nregion = \"us-east-1\"\n{auth}"),
    )
    .replace("provider = \"anthropic\"", "provider = \"bedrock\"")
}

#[test]
fn bedrock_bearer_without_token_is_refused_naming_the_variable() {
    let s = refused(&bedrock_cfg("auth = \"bearer\"\n"), &with_api_key());
    assert!(s.contains("AWS_BEARER_TOKEN_BEDROCK"), "{s}");
}

#[test]
fn bedrock_without_region_is_refused() {
    let t = bedrock_cfg("auth = \"bearer\"\n").replace("region = \"us-east-1\"\n", "");
    let mut env = platform_env();
    env.push(("AWS_BEARER_TOKEN_BEDROCK", SECRET_BEDROCK_BEARER));
    let s = refused(&t, &env);
    assert!(s.contains("region"), "{s}");
}

#[test]
fn bedrock_sigv4_with_incomplete_aws_credentials_is_refused_without_echoing_them() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path().display().to_string();
    let mut env = platform_env();
    env.extend([
        ("HOME", home.as_str()),
        // A session token alone is not a usable credential set.
        ("AWS_SESSION_TOKEN", SECRET_AWS_SESSION),
    ]);
    let s = refused(&bedrock_cfg(""), &env);
    assert!(s.to_lowercase().contains("credential"), "{s}");
}

// ---------------------------------------------------- successful start logs

/// A valid configuration with fake credentials gets past every startup check;
/// whatever happens next (the Discord login fails with the fake token, or the
/// test stops it), nothing it prints contains a secret.
#[test]
fn successful_start_never_logs_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let path = dir.path().join("agents.toml");
    std::fs::write(&path, config_text(&data, "", "", &agent("ops", ""))).unwrap();
    let out_path = dir.path().join("out.log");
    let out_file = std::fs::File::create(&out_path).unwrap();
    let err_file = out_file.try_clone().unwrap();
    let mut env = with_api_key();
    // Keep this test away from the developer's Docker engine (startup must
    // still continue: the sandbox is only reported as unavailable).
    env.push(("DOCKER_HOST", "unix:///nonexistent/acc3-docker.sock"));
    let mut child = command(&path, &["run"], &env)
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::from(err_file))
        .spawn()
        .unwrap();
    let started = Instant::now();
    loop {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        if started.elapsed() > Duration::from_secs(20) {
            let _ = child.kill();
            let _ = child.wait();
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let s = std::fs::read_to_string(&out_path).unwrap();
    assert!(
        data.exists(),
        "startup checks must pass with valid settings:\n{s}"
    );
    assert_no_secrets(&s);
}

// ------------------------------------------------------------------- 9.3

fn record(agent: &str, input: u64, output: u64, cost: u64) -> UsageRecord {
    UsageRecord {
        agent_key: agents_store::testing::key_of(&aid(agent)),
        conversation_id: None,
        run_id: RunId::new(),
        provider: "anthropic".into(),
        model: "claude-opus-5-5".into(),
        input_tokens: input,
        output_tokens: output,
        cache_creation_tokens: 11,
        cache_read_tokens: 22,
        cost_micros: cost,
    }
}

/// The test tenant the fixture agents are created in (`agentsd usage --tenant`).
const BOOT: &str = "00000000-0000-4000-8000-000000000001";

async fn usage_setup() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agents.toml");
    std::fs::write(&path, config_text(dir.path(), "", "", "")).unwrap();
    let store = Store::open(dir.path().join("agents.db")).await.unwrap();
    acc3::agents_toml::create(
        &store,
        &format!(
            "{}{}{}",
            agent("alpha", ""),
            agent("beta", ""),
            agent("sleepy", "disabled = true")
        ),
        dir.path(),
        Default::default(),
    )
    .await;
    store
        .record_usage(&record("alpha", 1234, 567, 1_234_567))
        .await
        .unwrap();
    store.record_usage(&record("alpha", 1, 2, 3)).await.unwrap();
    store
        .record_usage(&record("beta", 424_242, 313_131, 98_765_432))
        .await
        .unwrap();
    store
        .record_usage(&record("sleepy", 5, 5, 5))
        .await
        .unwrap();
    drop(store);
    (dir, path)
}

fn today() -> String {
    chrono::Utc::now().date_naive().to_string()
}

#[tokio::test]
async fn usage_reports_only_the_requested_agent_with_six_decimal_usd() {
    let (_dir, path) = usage_setup().await;
    let t = today();
    let out = agentsd(
        &path,
        &[
            "usage", "--tenant", BOOT, "--agent", "alpha", "--from", &t, "--to", &t,
        ],
        &[],
    );
    let s = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(out.status.success(), "{}", all_output(&out));
    assert!(s.contains("alpha"), "{s}");
    assert!(s.contains('2'), "two calls: {s}");
    assert!(s.contains("1235"), "input total: {s}");
    assert!(s.contains("569"), "output total: {s}");
    assert!(s.contains("1.234570"), "cost in USD with 6 decimals: {s}");
    for other in ["beta", "sleepy", "424242", "313131", "98.765432"] {
        assert!(!s.contains(other), "`{other}` must not appear:\n{s}");
    }
}

#[tokio::test]
async fn usage_to_date_is_inclusive_and_ranges_outside_are_empty() {
    let (_dir, path) = usage_setup().await;
    let t = chrono::Utc::now().date_naive();
    let yesterday = (t - chrono::Duration::days(1)).to_string();
    let tomorrow = (t + chrono::Duration::days(1)).to_string();
    // [yesterday, today] includes today's records.
    let out = agentsd(
        &path,
        &[
            "usage",
            "--tenant",
            BOOT,
            "--agent",
            "beta",
            "--from",
            &yesterday,
            "--to",
            &t.to_string(),
        ],
        &[],
    );
    let s = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(out.status.success(), "{}", all_output(&out));
    assert!(s.contains("98.765432"), "{s}");
    // [yesterday, yesterday] and [tomorrow, tomorrow] are empty.
    for d in [&yesterday, &tomorrow] {
        let out = agentsd(
            &path,
            &[
                "usage", "--tenant", BOOT, "--agent", "beta", "--from", d, "--to", d,
            ],
            &[],
        );
        let s = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(out.status.success(), "{}", all_output(&out));
        assert!(s.contains("0.000000"), "{s}");
        assert!(!s.contains("98.765432"), "{s}");
    }
}

#[tokio::test]
async fn usage_of_a_disabled_agent_is_still_available() {
    let (_dir, path) = usage_setup().await;
    let t = today();
    let out = agentsd(
        &path,
        &[
            "usage", "--tenant", BOOT, "--agent", "sleepy", "--from", &t, "--to", &t,
        ],
        &[],
    );
    assert!(out.status.success(), "{}", all_output(&out));
    let s = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(s.contains("0.000005"), "{s}");
}

#[tokio::test]
async fn usage_rejects_unknown_agents_bad_dates_and_reversed_ranges() {
    let (_dir, path) = usage_setup().await;
    let t = today();
    let out = agentsd(
        &path,
        &[
            "usage", "--tenant", BOOT, "--agent", "ghost", "--from", &t, "--to", &t,
        ],
        &[],
    );
    assert!(!out.status.success());
    let s = all_output(&out);
    assert!(s.contains("ghost"), "{s}");
    assert!(!s.contains("98.765432") && !s.contains("1.234570"), "{s}");

    let out = agentsd(
        &path,
        &[
            "usage",
            "--tenant",
            BOOT,
            "--agent",
            "alpha",
            "--from",
            "2026/11/01",
            "--to",
            &t,
        ],
        &[],
    );
    assert!(!out.status.success(), "{}", all_output(&out));

    let out = agentsd(
        &path,
        &[
            "usage",
            "--tenant",
            BOOT,
            "--agent",
            "alpha",
            "--from",
            "2026-11-30",
            "--to",
            "2026-11-01",
        ],
        &[],
    );
    assert!(!out.status.success(), "{}", all_output(&out));

    let out = agentsd(&path, &["usage", "--tenant", BOOT, "--agent", "alpha"], &[]);
    assert!(!out.status.success(), "dates are required");
}

#[test]
fn usage_before_the_platform_ever_ran_is_a_clear_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agents.toml");
    std::fs::write(&path, config_text(dir.path(), "", "", &agent("alpha", ""))).unwrap();
    let out = agentsd(
        &path,
        &[
            "usage",
            "--tenant",
            BOOT,
            "--agent",
            "alpha",
            "--from",
            "2026-11-01",
            "--to",
            "2026-11-01",
        ],
        &[],
    );
    let s = all_output(&out);
    assert!(!s.contains("panicked"), "{s}");
    // Either an empty report or a clear error, never a crash.
    if out.status.success() {
        assert!(s.contains("0.000000"), "{s}");
    }
}

// ------------------------------------------------------- removed pieces

#[test]
fn login_subcommand_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agents.toml");
    let out = agentsd(&path, &["login", "ops"], &[]);
    assert!(!out.status.success());
    let help = agentsd(&path, &["--help"], &[]);
    let s = String::from_utf8_lossy(&help.stdout).to_string();
    assert!(s.contains("run") && s.contains("usage"), "{s}");
    assert!(!s.to_lowercase().contains("login"), "{s}");
}

#[test]
fn agentsd_crate_no_longer_references_the_cli_runtime_pieces() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
    for dep in ["agents-runtime-claude", "agents-runtime-codex", "rmcp"] {
        assert!(!manifest.contains(dep), "agentsd still depends on {dep}");
    }
    for entry in std::fs::read_dir(root.join("src")).unwrap() {
        let path = entry.unwrap().path();
        let src = std::fs::read_to_string(&path).unwrap();
        for needle in [
            "RuntimeAdapter",
            "McpProvisioner",
            "RunTokenRegistry",
            "DockerSandbox::",
            "agents_core::sandbox::Sandbox;",
            "login::",
        ] {
            assert!(
                !src.contains(needle),
                "{} still references `{needle}`",
                path.display()
            );
        }
    }
}

#[test]
fn example_config_is_valid_and_uses_model_provider_without_runtime() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let text = std::fs::read_to_string(root.join("agents.example.toml")).unwrap();
    assert!(text.contains("[model_provider]"), "{text}");
    let uncommented: String = text
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!uncommented.contains("runtime ="), "{uncommented}");
    let config = agents_core::config::Config::parse(&text).unwrap();
    assert!(config.console.is_some());
    assert!(!uncommented.contains("[[agent]]") && !uncommented.contains("[discord]"));
}

#[test]
fn configuration_docs_only_mention_existing_subcommands() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let doc = std::fs::read_to_string(root.join("docs/configuration.md")).unwrap();
    assert!(
        doc.contains("model_provider"),
        "docs must describe [model_provider]"
    );
    assert!(doc.contains("ANTHROPIC_API_KEY"));
    assert!(doc.contains("AWS_BEARER_TOKEN_BEDROCK"));
    for line in doc.lines() {
        let mut words = line.split_whitespace().peekable();
        while let Some(w) = words.next() {
            if w.trim_matches('`') == "agentsd"
                && let Some(next) = words.peek()
            {
                let sub = next.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-');
                if sub.is_empty() || sub.starts_with('-') {
                    continue;
                }
                assert!(
                    matches!(
                        sub,
                        "run"
                            | "ingress"
                            | "usage"
                            | "invite"
                            | "tenant"
                            | "billing"
                            | "admin"
                            | "account"
                            | "operator"
                            | "testing"
                    ),
                    "docs mention `agentsd {sub}`, which does not exist: {line}"
                );
            }
        }
    }
}

/// tenant-byok-providers 5.3: the operator report splits totals by
/// credential source and can filter by one.
#[tokio::test]
async fn usage_splits_platform_and_tenant_key_and_filters_by_source() {
    let (dir, path) = usage_setup().await;
    {
        let store = Store::open(dir.path().join("agents.db")).await.unwrap();
        let ts = store.test_tenant_store();
        ts.record_usage_with(
            &record("alpha", 100, 50, 7_000_000),
            agents_store::UsageMeta {
                source: agents_store::CredentialSource::Tenant,
                priced: true,
            },
        )
        .await
        .unwrap();
        ts.record_usage_with(
            &record("alpha", 9, 9, 0),
            agents_store::UsageMeta {
                source: agents_store::CredentialSource::Tenant,
                priced: false,
            },
        )
        .await
        .unwrap();
    }
    let t = today();
    let run = |extra: &[&str]| {
        let mut args = vec!["usage", "--tenant", BOOT, "--from", &t, "--to", &t];
        args.extend_from_slice(extra);
        let out = agentsd(&path, &args, &[]);
        assert!(out.status.success(), "{}", all_output(&out));
        String::from_utf8_lossy(&out.stdout).to_string()
    };

    let all = run(&[]);
    assert!(all.contains("by credential source:"), "{all}");
    // Platform: alpha 1.234570 + beta 98.765432 + sleepy 0.000005 (fixtures).
    assert!(
        all.contains("platform: calls 4, cost (USD) 100.000007"),
        "{all}"
    );
    // platform-fixed-model D4: tenant-key calls show calls and tokens only,
    // no cost (not even the 7.000000 historical estimate).
    assert!(
        all.contains("tenant: calls 2, input tokens 109, output tokens 59 (billed by the provider"),
        "{all}"
    );
    assert!(!all.contains("7.000000"), "{all}");
    assert!(all.contains("[tenant]"), "{all}");

    let platform = run(&["--source", "platform"]);
    assert!(
        platform.contains("credential source: platform"),
        "{platform}"
    );
    assert!(platform.contains("cost (USD): 100.000007"), "{platform}");
    assert!(!platform.contains("tenant: calls"), "{platform}");

    let tenant = run(&["--source", "tenant"]);
    assert!(tenant.contains("model calls: 2"), "{tenant}");
    assert!(tenant.contains("cost (USD): 0.000000"), "{tenant}");
    assert!(!tenant.contains("7.000000"), "{tenant}");
    assert!(!tenant.contains("platform: calls"), "{tenant}");
    assert!(!tenant.contains("98.765432"), "{tenant}");

    // One agent and one source together.
    let one = run(&["--agent", "alpha", "--source", "tenant"]);
    assert!(one.contains("model calls: 2"), "{one}");
    assert!(!one.contains("beta"), "{one}");

    let bad = agentsd(
        &path,
        &[
            "usage", "--tenant", BOOT, "--from", &t, "--to", &t, "--source", "nobody",
        ],
        &[],
    );
    assert!(!bad.status.success());
}
