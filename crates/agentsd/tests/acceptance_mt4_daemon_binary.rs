//! Multi-tenancy wave 4 acceptance (independent tester): the real
//! `agentsd run` binary assembled from the database.
//!
//! - it starts without `DISCORD_BOT_TOKEN` (and ignores one that is set);
//! - the console and its OAuth callback are mounted on the web listener;
//! - a workspace left in `deleting` is deleted at startup;
//! - a change made with the operator CLI while it runs is picked up by the
//!   production poller within the 2 s interval (plus a margin) and handled
//!   once;
//! - SIGTERM shuts it down cleanly;
//! - nothing it prints contains a secret.
//!
//! Docker is pointed at a socket that does not exist, so this test never
//! touches the developer's container engine. No tenant has a bot, so no
//! Discord connection is attempted.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use agents_store::Store;

const MASTER_KEY: &str = "QUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUE=";
const CLIENT_SECRET: &str = "MT4-CONSOLE-CLIENT-SECRET-77zz";
const LINK_KEY: &str = "MT4-LINK-SIGNING-SECRET-66yy";
const API_KEY: &str = "sk-ant-MT4-API-KEY-SECRET-55xx";
const BOT_TOKEN_ENV: &str = "MT4-STALE-BOT-TOKEN-SECRET-44ww";

const SECRETS: &[&str] = &[MASTER_KEY, CLIENT_SECRET, LINK_KEY, API_KEY, BOT_TOKEN_ENV];

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn config(data: &Path, port: u16) -> String {
    format!(
        r#"
data_dir = "{}"
public_url = "https://agents.example.com"
[server]
listen = "127.0.0.1:{port}"
[runtime_image]
image = "agents-tools:dev"
[console]
client_id = "123456789012345678"
[model_provider]
kind = "anthropic"
model = "claude-opus-5-5"
[model_provider.price]
input_per_mtok_micros = 4000000
output_per_mtok_micros = 20000000
cache_write_per_mtok_micros = 5000000
cache_read_per_mtok_micros = 200000
"#,
        data.display()
    )
}

fn base_command(config: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentsd"));
    cmd.arg("--config").arg(config);
    for k in [
        "AGENTS_CONFIG",
        "GOOGLE_CLIENT_SECRET",
        "AWS_BEARER_TOKEN_BEDROCK",
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_SESSION_TOKEN",
        "AWS_PROFILE",
    ] {
        cmd.env_remove(k);
    }
    cmd.env("NO_COLOR", "1").env("RUST_LOG", "info");
    cmd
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

fn status_line(resp: &str) -> &str {
    resp.lines().next().unwrap_or("")
}

struct Running {
    child: Child,
    log: std::path::PathBuf,
}

impl Running {
    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn wait_for(&mut self, needle: &str, limit: Duration) -> Duration {
        let start = Instant::now();
        loop {
            if self.log().contains(needle) {
                return start.elapsed();
            }
            if let Some(status) = self.child.try_wait().unwrap() {
                panic!(
                    "agentsd exited ({status}) before `{needle}`:\n{}",
                    self.log()
                );
            }
            assert!(
                start.elapsed() < limit,
                "timed out waiting for `{needle}`:\n{}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agentsd_run_assembles_from_the_database_and_polls_cli_changes() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let port = free_port();
    let cfg = dir.path().join("agents.toml");
    std::fs::write(&cfg, config(&data, port)).unwrap();

    // Prepare the database: an active tenant and one stuck in `deleting`.
    let (active, stuck) = {
        let store = Store::open(data.join("agents.db")).await.unwrap();
        let active = store
            .operator()
            .create_tenant("acme", "u-a")
            .await
            .unwrap()
            .id;
        let stuck = store
            .operator()
            .create_tenant("gone", "u-g")
            .await
            .unwrap()
            .id;
        assert!(store.operator().mark_deleting(stuck).await.unwrap());
        drop(store);
        (active, stuck)
    };

    let log = dir.path().join("agentsd.log");
    let out = std::fs::File::create(&log).unwrap();
    let child = base_command(&cfg)
        .arg("run")
        .env("AGENTS_MASTER_KEY", MASTER_KEY)
        .env("AGENTS_LINK_SIGNING_KEY", LINK_KEY)
        .env("DISCORD_CLIENT_SECRET", CLIENT_SECRET)
        .env("ANTHROPIC_API_KEY", API_KEY)
        // A leftover from the single-tenant era: ignored.
        .env("DISCORD_BOT_TOKEN", BOT_TOKEN_ENV)
        .env("DOCKER_HOST", "unix:///nonexistent/mt4-docker.sock")
        .stdout(Stdio::from(out.try_clone().unwrap()))
        .stderr(Stdio::from(out))
        .spawn()
        .unwrap();
    let mut d = Running { child, log };
    d.wait_for("agentsd is running", Duration::from_secs(30));

    // The console is mounted.
    let login = http_get(port, "/console/login");
    assert!(status_line(&login).contains(" 200"), "{login}");
    let home = http_get(port, "/console");
    assert!(
        !status_line(&home).contains(" 404"),
        "console home must be mounted: {home}"
    );

    // The stuck workspace was deleted at startup.
    let list = base_command(&cfg)
        .args(["tenant", "list"])
        .output()
        .unwrap();
    let list_text = String::from_utf8_lossy(&list.stdout).to_string();
    assert!(list.status.success(), "{list_text}");
    assert!(list_text.contains(&active.to_string()), "{list_text}");
    assert!(!list_text.contains(&stuck.to_string()), "{list_text}");

    // A CLI change while the daemon runs is polled by the daemon.
    let before = d.log().matches("tenant event").count();
    let out = base_command(&cfg)
        .args(["tenant", "suspend", &active.to_string()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let issued = Instant::now();
    let mut seen = false;
    while issued.elapsed() < Duration::from_millis(2900) {
        if d.log().matches("tenant event").count() > before {
            seen = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        seen,
        "the daemon did not pick up the CLI change within 2 s (+margin):\n{}",
        d.log()
    );
    // Handled once: later ticks do not log it again.
    std::thread::sleep(Duration::from_millis(4500));
    assert_eq!(
        d.log().matches("tenant event").count(),
        before + 1,
        "each row once:\n{}",
        d.log()
    );

    // SIGTERM: clean shutdown.
    let pid = d.child.id().to_string();
    assert!(
        Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    let start = Instant::now();
    let status = loop {
        if let Some(s) = d.child.try_wait().unwrap() {
            break s;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "agentsd did not stop on SIGTERM:\n{}",
            d.log()
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    let text = d.log();
    assert!(status.success(), "clean exit expected ({status}):\n{text}");
    assert!(text.contains("agentsd stopped"), "{text}");
    for s in SECRETS {
        assert!(!text.contains(s), "secret leaked into the log:\n{text}");
    }
    assert!(!text.contains("DISCORD_BOT_TOKEN"), "{text}");
}
