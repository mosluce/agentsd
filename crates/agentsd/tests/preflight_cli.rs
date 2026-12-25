//! `agentsd preflight` (prod-to-vps tasks 1.2 / 1.3): the report
//! lines and exit codes for a good snapshot, a configuration error, a
//! missing data directory, a non-loopback `--serve` address and a master key
//! that does not match the database, and `--serve` itself. Never prints a
//! secret. The tests that need every check to pass need a Docker engine with
//! the `agents-tools:dev` image (they use `runtime = "runc"`, so gVisor is
//! not required) and are skipped without one.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use agents_store::{KeyProvider, MasterKey, NewBot, NewModelKey, PersonId, SecretString, Store};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

const MASTER_KEY_BYTE: u8 = 0x43;
const OTHER_KEY_BYTE: u8 = 0x44;
const LINK_KEY: &str = "SECRET-LINK-KEY-0123456789";
const CLIENT_SECRET: &str = "SECRET-CLIENT-SECRET-0123456789";
const API_KEY: &str = "sk-ant-api03-SECRET-PLATFORM-KEY-0123";
const BOT_TOKEN: &str = "MTIz.SECRET-TENANT-BOT-TOKEN-0123456789";
const MODEL_KEY: &str = "sk-ant-api03-SECRET-TENANT-MODEL-KEY-0123";

fn key_b64(byte: u8) -> String {
    STANDARD.encode([byte; 32])
}

fn secrets() -> Vec<String> {
    vec![
        key_b64(MASTER_KEY_BYTE),
        key_b64(OTHER_KEY_BYTE),
        LINK_KEY.into(),
        CLIENT_SECRET.into(),
        API_KEY.into(),
        BOT_TOKEN.into(),
        MODEL_KEY.into(),
    ]
}

/// A configuration with `[console]`, a runc sandbox (no gVisor needed) and
/// a `data_dir` that preflight must ignore in favour of `--data-dir`.
fn config(dir: &Path, extra: &str) -> PathBuf {
    let path = dir.join("agents.toml");
    std::fs::write(
        &path,
        format!(
            r#"
data_dir = "{}"
public_url = "https://agents.example.com"
[server]
listen = "127.0.0.1:18999"
client_ip_header = "CF-Connecting-IP"
[runtime_image]
image = "agents-tools:dev"
[console]
client_id = "123456789012345678"
[sandbox]
runtime = "runc"
[model_provider]
kind = "anthropic"
model = "claude-opus-5-5"
[model_provider.price]
input_per_mtok_micros = 4000000
output_per_mtok_micros = 20000000
cache_write_per_mtok_micros = 5000000
cache_read_per_mtok_micros = 200000
{extra}
"#,
            dir.join("configured-data-dir").display()
        ),
    )
    .unwrap();
    path
}

fn command(config: &Path, args: &[&str], master_key: u8) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentsd"));
    cmd.arg("--config").arg(config).arg("preflight").args(args);
    for k in [
        "AGENTS_CONFIG",
        "DISCORD_BOT_TOKEN",
        "GOOGLE_CLIENT_SECRET",
        "AWS_BEARER_TOKEN_BEDROCK",
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_SESSION_TOKEN",
        "AWS_PROFILE",
        "OPENAI_API_KEY",
        "LINE_CHANNEL_SECRET",
        "LINE_CHANNEL_ACCESS_TOKEN",
        "GITHUB_CLIENT_SECRET",
        "GITHUB_APP_PRIVATE_KEY",
        "GITHUB_APP_PRIVATE_KEY_FILE",
    ] {
        cmd.env_remove(k);
    }
    cmd.env("NO_COLOR", "1")
        .env("RUST_LOG", "info")
        .env("AGENTS_MASTER_KEY", key_b64(master_key))
        .env("AGENTS_LINK_SIGNING_KEY", LINK_KEY)
        .env("DISCORD_CLIENT_SECRET", CLIENT_SECRET)
        .env("ANTHROPIC_API_KEY", API_KEY);
    cmd
}

fn preflight(config: &Path, args: &[&str], master_key: u8) -> Output {
    command(config, args, master_key).output().unwrap()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn all_output(out: &Output) -> String {
    format!("{}{}", stdout(out), String::from_utf8_lossy(&out.stderr))
}

fn assert_no_secret(text: &str) {
    for s in secrets() {
        assert!(!text.contains(&s), "output contains a secret:\n{text}");
    }
}

/// A data directory holding a database with one encrypted value of two
/// kinds, encrypted with `key_byte`.
async fn snapshot(dir: &Path, key_byte: u8) -> PathBuf {
    let data = dir.join("snapshot");
    std::fs::create_dir_all(&data).unwrap();
    let key = MasterKey::from_base64(&key_b64(key_byte)).unwrap();
    let store = Store::open(data.join("agents.db")).await.unwrap();
    let tenant = store
        .operator()
        .create_tenant("acme", "111111111111111111")
        .await
        .unwrap();
    let ts = store.tenant(tenant.id);
    ts.set_bot(
        &key,
        &NewBot {
            application_id: "222222222222222222".into(),
            bot_user_id: "333333333333333333".into(),
            bot_name: "acme-bot".into(),
            token: SecretString::new(BOT_TOKEN),
        },
    )
    .await
    .unwrap();
    ts.set_model_key(
        &key,
        &NewModelKey {
            provider: KeyProvider::Anthropic,
            key: SecretString::new(MODEL_KEY),
            created_by: "111111111111111111".into(),
        },
    )
    .await
    .unwrap();
    // The owner has console 2FA on (console-totp-2fa D9).
    let owner = PersonId::from_stored("111111111111111111");
    let now = chrono::Utc::now();
    let secret = store.mfa().start_setup(&key, &owner, now).await.unwrap();
    let code =
        agents_store::mfa::totp::code_at(&secret, agents_store::mfa::totp::step_of(now)).unwrap();
    store
        .mfa()
        .confirm_setup(&key, &owner, &code, None, now)
        .await
        .unwrap();
    data
}

/// True when no Docker engine answers.
fn skip_without_docker() -> bool {
    let up = Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .output()
        .is_ok_and(|o| o.status.success());
    if up {
        return false;
    }
    assert!(
        std::env::var("AGENTS_TEST_REQUIRE_DOCKER").as_deref() != Ok("1"),
        "no Docker engine reachable but AGENTS_TEST_REQUIRE_DOCKER=1"
    );
    eprintln!("SKIPPED: no Docker engine reachable");
    true
}

fn line<'a>(text: &'a str, prefix: &str) -> &'a str {
    text.lines()
        .find(|l| l.starts_with(prefix))
        .unwrap_or_else(|| panic!("no `{prefix}` line in:\n{text}"))
}

#[tokio::test]
async fn a_matching_snapshot_passes_the_database_and_decrypt_checks() {
    let dir = tempfile::tempdir().unwrap();
    let data = snapshot(dir.path(), MASTER_KEY_BYTE).await;
    let cfg = config(dir.path(), "");
    let out = preflight(
        &cfg,
        &["--data-dir", data.to_str().unwrap()],
        MASTER_KEY_BYTE,
    );
    let text = stdout(&out);
    assert_no_secret(&all_output(&out));
    assert_eq!(line(&text, "config:"), "config: ok");
    assert!(
        line(&text, "model credentials:").starts_with("model credentials: ok"),
        "{text}"
    );
    assert!(line(&text, "database:").contains("existing, migrations applied, schema version"));
    assert!(line(&text, "database:").contains(&data.display().to_string()));
    assert_eq!(
        line(&text, "decrypt tenant_bots:"),
        "decrypt tenant_bots: ok (1 ok)"
    );
    assert_eq!(
        line(&text, "decrypt tenant_model_keys:"),
        "decrypt tenant_model_keys: ok (1 ok)"
    );
    assert_eq!(
        line(&text, "decrypt drive_credentials:"),
        "decrypt drive_credentials: ok (0 ok)"
    );
    assert_eq!(
        line(&text, "decrypt person_totp:"),
        "decrypt person_totp: ok (1 ok)"
    );
    assert_eq!(
        line(&text, "google connectors:"),
        "google connectors: ok (not configured)"
    );
    assert!(!text.contains("github connector:"), "{text}");
    // The configured data_dir is never used.
    assert!(!dir.path().join("configured-data-dir").exists());
    // Exit code and the last line agree.
    let last = text.lines().last().unwrap();
    assert_eq!(out.status.success(), last == "preflight: OK", "{text}");
    assert_eq!(out.status.success(), !text.contains("FAILED"), "{text}");
    if !skip_without_docker() {
        assert_eq!(line(&text, "container engine:"), "container engine: ok");
        assert!(line(&text, "sandbox runtime:").starts_with("sandbox runtime: ok (runc"));
        if std::env::var("AGENTS_TEST_REQUIRE_DOCKER").as_deref() == Ok("1") {
            assert!(out.status.success(), "{}", all_output(&out));
        }
    }
}

/// github-connector 8.2: with `[github]`, the host's `git` is checked;
/// the App secrets are never printed.
#[tokio::test]
async fn github_checks_the_host_git() {
    const GITHUB_SECRET: &str = "SECRET-GITHUB-CLIENT-0123456789";
    let dir = tempfile::tempdir().unwrap();
    let data = snapshot(dir.path(), MASTER_KEY_BYTE).await;
    let cfg = config(
        dir.path(),
        "[github]\napp_id = 1\nclient_id = \"Iv23liCLIENT\"\nslug = \"agents-test\"\n",
    );
    let pem = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../connector-github/tests/fixtures/test-app-key.pem"
    );
    let out = command(
        &cfg,
        &["--data-dir", data.to_str().unwrap()],
        MASTER_KEY_BYTE,
    )
    .env("GITHUB_CLIENT_SECRET", GITHUB_SECRET)
    .env("GITHUB_APP_PRIVATE_KEY_FILE", pem)
    .output()
    .unwrap();
    let text = stdout(&out);
    let all = all_output(&out);
    assert_no_secret(&all);
    assert!(!all.contains(GITHUB_SECRET), "{all}");
    assert!(!all.contains("PRIVATE KEY"), "{all}");
    assert!(
        line(&text, "github connector:")
            .starts_with("github connector: ok (app agents-test, git version"),
        "{text}"
    );
    assert_eq!(
        line(&text, "decrypt github_connections:"),
        "decrypt github_connections: ok (0 ok)"
    );
}

#[tokio::test]
async fn a_wrong_master_key_fails_with_counts_per_kind_and_no_secret() {
    let dir = tempfile::tempdir().unwrap();
    let data = snapshot(dir.path(), MASTER_KEY_BYTE).await;
    let cfg = config(dir.path(), "");
    let out = preflight(
        &cfg,
        &["--data-dir", data.to_str().unwrap()],
        OTHER_KEY_BYTE,
    );
    let text = stdout(&out);
    assert_no_secret(&all_output(&out));
    assert!(!out.status.success(), "{text}");
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        line(&text, "decrypt tenant_bots:"),
        "decrypt tenant_bots: FAILED: 1 of 1 cannot be decrypted with AGENTS_MASTER_KEY (0 ok)"
    );
    assert_eq!(
        line(&text, "decrypt tenant_model_keys:"),
        "decrypt tenant_model_keys: FAILED: 1 of 1 cannot be decrypted with AGENTS_MASTER_KEY (0 ok)"
    );
    assert_eq!(
        line(&text, "decrypt calendar_credentials:"),
        "decrypt calendar_credentials: ok (0 ok)"
    );
    assert_eq!(
        line(&text, "decrypt person_totp:"),
        "decrypt person_totp: FAILED: 1 of 1 cannot be decrypted with AGENTS_MASTER_KEY (0 ok)"
    );
    assert!(
        text.lines()
            .last()
            .unwrap()
            .starts_with("preflight: FAILED (")
    );
}

#[tokio::test]
async fn a_configuration_error_stops_before_the_database() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("snapshot");
    std::fs::create_dir_all(&data).unwrap();
    // An unknown platform model.
    let cfg = config(dir.path(), "");
    let text = std::fs::read_to_string(&cfg)
        .unwrap()
        .replace("model = \"claude-opus-5-5\"", "model = \"no-such-model\"");
    std::fs::write(&cfg, text).unwrap();
    let out = preflight(
        &cfg,
        &["--data-dir", data.to_str().unwrap()],
        MASTER_KEY_BYTE,
    );
    let text = stdout(&out);
    assert_no_secret(&all_output(&out));
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(
        line(&text, "config:").starts_with("config: FAILED: "),
        "{text}"
    );
    assert!(text.contains("no-such-model"), "{text}");
    assert_eq!(
        text.lines().last().unwrap(),
        "preflight: FAILED (1 check failed)"
    );
    assert!(
        !data.join("agents.db").exists(),
        "database must not be created"
    );

    // A missing secret.
    let cfg = config(dir.path(), "");
    let out = command(
        &cfg,
        &["--data-dir", data.to_str().unwrap()],
        MASTER_KEY_BYTE,
    )
    .env_remove("AGENTS_LINK_SIGNING_KEY")
    .output()
    .unwrap();
    let text = stdout(&out);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(
        line(&text, "config:").contains("AGENTS_LINK_SIGNING_KEY"),
        "{text}"
    );
    assert!(!data.join("agents.db").exists());
}

#[tokio::test]
async fn a_missing_data_dir_is_not_created() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(dir.path(), "");
    let missing = dir.path().join("typo");
    let out = preflight(
        &cfg,
        &["--data-dir", missing.to_str().unwrap()],
        MASTER_KEY_BYTE,
    );
    let text = stdout(&out);
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert!(
        line(&text, "data_dir:").starts_with("data_dir: FAILED: "),
        "{text}"
    );
    assert!(!missing.exists());
}

#[tokio::test]
async fn a_non_loopback_serve_address_is_rejected_before_anything_runs() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("snapshot");
    std::fs::create_dir_all(&data).unwrap();
    let cfg = config(dir.path(), "");
    for bad in ["0.0.0.0:8081", "192.168.1.10:8081", "[::]:8081"] {
        let out = preflight(
            &cfg,
            &["--data-dir", data.to_str().unwrap(), "--serve", bad],
            MASTER_KEY_BYTE,
        );
        let text = all_output(&out);
        assert_eq!(out.status.code(), Some(2), "{bad}: {text}");
        assert!(text.contains("loopback"), "{bad}: {text}");
        assert!(stdout(&out).is_empty(), "{bad}: no check ran:\n{text}");
        assert!(!data.join("agents.db").exists());
    }
}

#[tokio::test]
async fn serve_answers_the_console_on_loopback_until_sigterm() {
    if skip_without_docker() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let data = snapshot(dir.path(), MASTER_KEY_BYTE).await;
    let cfg = config(dir.path(), "");
    let mut child = command(
        &cfg,
        &[
            "--data-dir",
            data.to_str().unwrap(),
            "--serve",
            "127.0.0.1:0",
        ],
        MASTER_KEY_BYTE,
    )
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .spawn()
    .unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut seen = String::new();
    let start = Instant::now();
    let url = loop {
        let mut l = String::new();
        if reader.read_line(&mut l).unwrap() == 0 {
            let _ = child.kill();
            let _ = child.wait();
            // The checks failed (e.g. no tool image): nothing is served.
            assert!(
                std::env::var("AGENTS_TEST_REQUIRE_DOCKER").as_deref() != Ok("1"),
                "preflight exited:\n{seen}"
            );
            eprintln!("SKIPPED: preflight checks failed here:\n{seen}");
            return;
        }
        seen.push_str(&l);
        if let Some(rest) = l.strip_prefix("serving: ") {
            break rest.split_whitespace().next().unwrap().to_owned();
        }
        assert!(start.elapsed() < Duration::from_secs(60), "{seen}");
    };
    assert!(seen.contains("preflight: OK"), "{seen}");
    assert!(url.starts_with("http://127.0.0.1:"), "{url}");
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let resp = client
        .get(format!("{url}/console/login"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "{seen}");
    // No LINE webhook while serving preflight: the route does not exist
    // (a POST-only route would answer GET with 405).
    let resp = client
        .get(format!("{url}/webhooks/line"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);

    let pid = child.id().to_string();
    assert!(
        Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    let status = child.wait().unwrap();
    let mut rest = String::new();
    for l in reader.lines() {
        rest.push_str(&l.unwrap());
        rest.push('\n');
    }
    assert!(status.success(), "{seen}{rest}");
    assert!(rest.contains("preflight: stopped"), "{seen}{rest}");
    assert_no_secret(&format!("{seen}{rest}"));
}
