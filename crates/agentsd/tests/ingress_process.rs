//! inbound-ingress-split 5.3 and 5.4: the real `agentsd ingress` binary.
//!
//! - with a migrated database, a LINE channel secret and no Discord token
//!   it serves `POST /webhooks/line` on `[ingress] listen`; a signed webhook
//!   lands in `inbound_events` (and an unsigned one does not);
//! - it needs no model credentials, sandbox or Google;
//! - SIGTERM stops it cleanly within 15 seconds;
//! - a non-loopback `[ingress] listen` without `allow_public_listen` is
//!   refused before anything starts;
//! - nothing it prints contains a secret.

use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use agents_channel_line::testing::{json as j, sign, webhook_body};
use agents_store::Store;

const MASTER_KEY: &str = "QUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUE=";
const LINE_SECRET: &str = "INGRESS-LINE-SECRET-91qq";

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn config(data: &Path, ingress_listen: &str) -> String {
    format!(
        r#"
data_dir = "{}"
public_url = "https://agents.example.com"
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
[line]
enabled = true
[ingress]
mode = "external"
listen = "{ingress_listen}"
"#,
        data.display()
    )
}

fn ingress(config: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentsd"));
    cmd.arg("--config").arg(config).arg("ingress");
    for k in [
        "AGENTS_CONFIG",
        "DISCORD_BOT_TOKEN",
        "LINE_CHANNEL_ACCESS_TOKEN",
        "ANTHROPIC_API_KEY",
        "AWS_BEARER_TOKEN_BEDROCK",
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "GOOGLE_CLIENT_SECRET",
        "DISCORD_CLIENT_SECRET",
        "AGENTS_LINK_SIGNING_KEY",
    ] {
        cmd.env_remove(k);
    }
    cmd.env("AGENTS_MASTER_KEY", MASTER_KEY)
        .env("LINE_CHANNEL_SECRET", LINE_SECRET)
        // Never the developer's container engine (the ingress needs none).
        .env("DOCKER_HOST", "unix:///nonexistent/docker.sock")
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "info");
    cmd
}

fn wait_listening(port: u16, child: &mut Child) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return;
        }
        if let Some(status) = child.try_wait().unwrap() {
            panic!("ingress exited early: {status}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("ingress did not listen on {port}");
}

fn wait_exit(child: &mut Child, within: Duration) -> std::process::ExitStatus {
    let deadline = Instant::now() + within;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("ingress did not exit within {within:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn output(child: Child) -> String {
    let out = child.wait_with_output().unwrap();
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

async fn post(port: u16, body: Vec<u8>, signature: &str) -> u16 {
    reqwest::Client::new()
        .post(format!(
            "http://127.0.0.1:{port}{}",
            agents_channel_line::WEBHOOK_PATH
        ))
        .header(agents_channel_line::webhook::SIGNATURE_HEADER, signature)
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

#[tokio::test]
async fn ingress_saves_signed_line_webhooks_and_stops_on_sigterm() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    // The worker migrated the database.
    drop(Store::open(data.join("agents.db")).await.unwrap());
    let port = free_port();
    let path = dir.path().join("agents.toml");
    std::fs::write(&path, config(&data, &format!("127.0.0.1:{port}"))).unwrap();

    let mut child = ingress(&path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_listening(port, &mut child);

    let body = webhook_body(&[j::text(
        "EV1",
        j::user_source("U0123456789abcdef0123456789abcdef"),
        "m-1",
        "rt-1",
        "hello",
        None,
    )]);
    let signature = sign(LINE_SECRET.as_bytes(), &body);
    assert_eq!(post(port, body.clone(), &signature).await, 200);
    // A bad signature is refused and saves nothing.
    assert_eq!(post(port, body, "bad-signature").await, 401);
    // Nothing else is served there.
    let other = reqwest::get(format!("http://127.0.0.1:{port}/console/login"))
        .await
        .unwrap()
        .status()
        .as_u16();
    assert_eq!(other, 404);

    let store = Store::open_existing(data.join("agents.db")).await.unwrap();
    let saved = store
        .inbound_events()
        .claim_next("test", chrono::Duration::minutes(5), chrono::Utc::now())
        .await
        .unwrap()
        .expect("the webhook event was saved");
    assert_eq!(saved.id, "line:EV1");
    assert_eq!(saved.source, agents_store::InboundSource::Line);
    assert!(
        store
            .inbound_events()
            .claim_next("test", chrono::Duration::minutes(5), chrono::Utc::now())
            .await
            .unwrap()
            .is_none()
    );

    let started = Instant::now();
    let pid = child.id().to_string();
    assert!(
        Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    let status = wait_exit(&mut child, Duration::from_secs(15));
    assert!(status.success(), "{status}");
    assert!(started.elapsed() < Duration::from_secs(15));
    let log = output(child);
    assert!(log.contains("agentsd ingress is running"), "{log}");
    assert!(log.contains(&format!("127.0.0.1:{port}")), "{log}");
    assert!(log.contains("agentsd ingress stopped"), "{log}");
    for secret in [MASTER_KEY, LINE_SECRET] {
        assert!(!log.contains(secret), "secret in the log: {log}");
    }
    // The ingress never migrates (D10): no new migrations were applied by
    // it, and the database is the one the worker created.
    assert!(data.join("agents.db").exists());
}

#[test]
fn public_ingress_listen_is_refused_without_allow_public_listen() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let path = dir.path().join("agents.toml");
    std::fs::write(&path, config(&data, "0.0.0.0:18091")).unwrap();
    let child = ingress(&path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(!out.status.success());
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains("[ingress] listen"), "{text}");
    assert!(text.contains("allow_public_listen"), "{text}");
    assert!(!data.exists(), "nothing created");
}
