//! Multi-tenancy wave 4 acceptance, round 2 (independent tester): the real
//! `agentsd run` binary.
//!
//! - an old `[[agent]]` / `[discord]` block stops the start with a non-zero
//!   exit, names the block and the web console, echoes no value of the file
//!   and creates nothing;
//! - with `[console]` and no `DISCORD_CLIENT_SECRET` the error names only
//!   that variable, even when a stale `DISCORD_BOT_TOKEN` is set (its value is
//!   never printed and it is never asked for);
//! - with `[console]` and `[google]` the console and the Drive OAuth routes
//!   are served by the same web listener.
//!
//! Docker points at a socket that does not exist; no tenant has a bot.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const MASTER_KEY: &str = "QUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUE=";
const CLIENT_SECRET: &str = "MT4R2-CONSOLE-CLIENT-SECRET-31aa";
const LINK_KEY: &str = "MT4R2-LINK-SIGNING-SECRET-32bb";
const API_KEY: &str = "sk-ant-MT4R2-API-KEY-SECRET-33cc";
const GOOGLE_SECRET: &str = "MT4R2-GOOGLE-CLIENT-SECRET-34dd";
const STALE_BOT_TOKEN: &str = "MT4R2-STALE-BOT-TOKEN-SECRET-35ee";
const SECRETS: &[&str] = &[
    MASTER_KEY,
    CLIENT_SECRET,
    LINK_KEY,
    API_KEY,
    GOOGLE_SECRET,
    STALE_BOT_TOKEN,
];

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn config(data: &Path, port: u16, extra: &str) -> String {
    format!(
        r#"
data_dir = "{}"
public_url = "https://agents.example.com"
[server]
listen = "127.0.0.1:{port}"
[runtime_image]
image = "agents-tools:dev"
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
        data.display()
    )
}

const CONSOLE: &str = "[console]\nclient_id = \"123456789012345678\"\n";
const GOOGLE: &str = "[google]\nclient_id = \"1234567890-abc.apps.googleusercontent.com\"\napi_key = \"AIza-mt4r2\"\nproject_number = \"1234567890\"\n";

fn command(cfg: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentsd"));
    cmd.arg("--config").arg(cfg).arg("run");
    for k in [
        "AGENTS_CONFIG",
        "GOOGLE_CLIENT_SECRET",
        "DISCORD_CLIENT_SECRET",
        "AWS_BEARER_TOKEN_BEDROCK",
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_SESSION_TOKEN",
        "AWS_PROFILE",
    ] {
        cmd.env_remove(k);
    }
    cmd.env("NO_COLOR", "1")
        .env("RUST_LOG", "info")
        .env("AGENTS_MASTER_KEY", MASTER_KEY)
        .env("AGENTS_LINK_SIGNING_KEY", LINK_KEY)
        .env("ANTHROPIC_API_KEY", API_KEY)
        .env("DISCORD_BOT_TOKEN", STALE_BOT_TOKEN)
        .env("DOCKER_HOST", "unix:///nonexistent/mt4r2-docker.sock");
    cmd
}

fn assert_no_secret(text: &str) {
    for s in SECRETS {
        assert!(!text.contains(s), "secret leaked:\n{text}");
    }
}

fn run_to_exit(mut cmd: Command) -> (bool, String) {
    let out = cmd.output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

#[test]
fn old_blocks_stop_the_binary_without_echoing_values_or_creating_anything() {
    let cases = [
        (
            "[[agent]]",
            "[[agent]]\nid = \"ops\"\nname = \"MT4R2-AGENT-NAME-VALUE\"\nmodel = \"claude-opus-5-5\"\ninstructions = \"MT4R2-INSTRUCTIONS-VALUE\"\n",
        ),
        (
            "[discord]",
            "[discord]\ntoken = \"MT4R2-DISCORD-TOKEN-VALUE\"\nallowed_guilds = [\"MT4R2-GUILD-VALUE\"]\n",
        ),
    ];
    for (block, text) in cases {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let cfg = dir.path().join("agents.toml");
        std::fs::write(&cfg, config(&data, free_port(), text)).unwrap();
        let (ok, out) = run_to_exit(command(&cfg));
        assert!(!ok, "{block}: must not start:\n{out}");
        let name = block.trim_matches(|c| c == '[' || c == ']');
        assert!(out.contains(name), "{block}: block not named:\n{out}");
        assert!(
            out.contains("console"),
            "{block}: must point to the web console:\n{out}"
        );
        assert!(
            !out.contains("MT4R2-"),
            "{block}: a value was echoed:\n{out}"
        );
        assert!(!data.exists(), "{block}: nothing is created");
    }
}

#[test]
fn console_without_client_secret_names_only_that_variable() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let cfg = dir.path().join("agents.toml");
    std::fs::write(&cfg, config(&data, free_port(), CONSOLE)).unwrap();
    let (ok, out) = run_to_exit(command(&cfg));
    assert!(!ok, "must not start:\n{out}");
    assert!(out.contains("DISCORD_CLIENT_SECRET"), "{out}");
    assert!(
        !out.contains("DISCORD_BOT_TOKEN"),
        "the removed variable is never asked for:\n{out}"
    );
    assert_no_secret(&out);
    assert!(!data.exists(), "nothing is created");
}

fn http_get(port: u16, path: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: agents.example.com\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    out
}

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn console_and_drive_routes_share_the_web_listener() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let port = free_port();
    let cfg = dir.path().join("agents.toml");
    std::fs::write(&cfg, config(&data, port, &format!("{CONSOLE}{GOOGLE}"))).unwrap();
    let log = dir.path().join("agentsd.log");
    let file = std::fs::File::create(&log).unwrap();
    let mut cmd = command(&cfg);
    cmd.env("DISCORD_CLIENT_SECRET", CLIENT_SECRET)
        .env("GOOGLE_CLIENT_SECRET", GOOGLE_SECRET)
        .stdout(Stdio::from(file.try_clone().unwrap()))
        .stderr(Stdio::from(file));
    let mut child = Running(cmd.spawn().unwrap());
    let read = || std::fs::read_to_string(&log).unwrap_or_default();
    let start = Instant::now();
    while !read().contains("agentsd is running") {
        if let Some(status) = child.0.try_wait().unwrap() {
            panic!("agentsd exited ({status}):\n{}", read());
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "did not start:\n{}",
            read()
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    let login = http_get(port, "/console/login");
    assert!(
        login.lines().next().unwrap_or("").contains(" 200"),
        "{login}"
    );
    // Without a valid signed link the Drive routes refuse, but they exist.
    for path in ["/drive/connect", "/drive/callback", "/drive/picker"] {
        let resp = http_get(port, path);
        let status = resp.lines().next().unwrap_or("");
        assert!(
            !status.contains(" 404") && !status.is_empty(),
            "{path} must be mounted: {resp}"
        );
        assert_no_secret(&resp);
    }
    assert_no_secret(&login);

    // SIGTERM: clean stop.
    let _ = Command::new("kill")
        .arg("-TERM")
        .arg(child.0.id().to_string())
        .status();
    let start = Instant::now();
    let status = loop {
        if let Some(s) = child.0.try_wait().unwrap() {
            break s;
        }
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "no clean stop:\n{}",
            read()
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "{status}:\n{}", read());
    assert_no_secret(&read());
}
