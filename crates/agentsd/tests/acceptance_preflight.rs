//! Acceptance (prod-to-vps, task 1.4): `agentsd preflight` has no side
//! effects, judged against spec platform-deployment "無副作用的預檢模式"
//! (all four scenarios).
//!
//! Black-box: the `agentsd` binary is run as a child process; the database is
//! prepared and inspected only through the public `agents-store` API.
//!
//! - A DB copy passes (exit 0 where Docker and the tool image are present),
//!   migrations are applied to the copy in `--data-dir` only and nothing
//!   outside `--data-dir` (the configured `data_dir`, `$HOME`, the working
//!   directory) is touched.
//! - A wrong master key fails with a per-kind count and prints no secret.
//! - Discord (shared bot and a tenant bot) and LINE are configured, but no
//!   outbound HTTP(S) connection is attempted: every proxy variable points
//!   at a local listener that counts connections.
//! - A due schedule is neither run nor advanced.
//! - Docker (skipped without an engine, required in Lima): a pre-existing
//!   container labelled as this instance survives and the engine sees no
//!   container being created, started or removed.
//! - `--serve` rejects anything but a loopback IP literal before running a
//!   check, and on loopback answers the console while no channel, scheduler
//!   or container starts, until SIGTERM.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use agents_core::AgentId;
use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_store::{
    AgentDefinition, KeyProvider, MasterKey, NewBot, NewModelKey, NewSchedule, SecretString, Store,
};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chrono::{DateTime, Utc};

const KEY_A: u8 = 0x51;
const KEY_B: u8 = 0x52;
const KEY_WRONG: u8 = 0x53;
const LINK_KEY: &str = "ACC-SECRET-LINK-KEY-9f8e7d6c5b4a";
const CLIENT_SECRET: &str = "ACC-SECRET-DISCORD-CLIENT-9f8e7d6c";
const API_KEY: &str = "sk-ant-api03-ACC-SECRET-PLATFORM-9f8e7d";
const SHARED_BOT_TOKEN: &str = "MTk5.ACC-SECRET-SHARED-BOT-TOKEN-9f8e7d";
const LINE_SECRET: &str = "acc-secret-line-channel-secret-9f8e7d";
const LINE_TOKEN: &str = "ACC-SECRET-LINE-ACCESS-TOKEN-9f8e7d6c";
const BOT_TOKEN_A: &str = "MTEx.ACC-SECRET-TENANT-A-BOT-9f8e7d";
const BOT_TOKEN_B: &str = "MTIy.ACC-SECRET-TENANT-B-BOT-9f8e7d";
const MODEL_KEY_A: &str = "sk-ant-api03-ACC-SECRET-TENANT-A-MODEL";
const DRIVE_TOKEN_A: &str = "1//ACC-SECRET-DRIVE-REFRESH-9f8e7d";
const CAL_TOKEN_A: &str = "1//ACC-SECRET-CALENDAR-REFRESH-9f8e7d";
const MODEL: &str = "claude-opus-5-5";

/// Serialises the tests that watch the Docker engine for container events.
static DOCKER_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn key_b64(byte: u8) -> String {
    STANDARD.encode([byte; 32])
}

fn master_key(byte: u8) -> MasterKey {
    MasterKey::from_base64(&key_b64(byte)).unwrap()
}

fn secrets() -> Vec<String> {
    vec![
        key_b64(KEY_A),
        key_b64(KEY_B),
        key_b64(KEY_WRONG),
        LINK_KEY.into(),
        CLIENT_SECRET.into(),
        API_KEY.into(),
        SHARED_BOT_TOKEN.into(),
        LINE_SECRET.into(),
        LINE_TOKEN.into(),
        BOT_TOKEN_A.into(),
        BOT_TOKEN_B.into(),
        MODEL_KEY_A.into(),
        DRIVE_TOKEN_A.into(),
        CAL_TOKEN_A.into(),
    ]
}

fn assert_no_secret(text: &str) {
    for s in secrets() {
        assert!(
            !text.contains(&s),
            "output contains a secret value (redacted here); output:\n{}",
            text.replace(&s, "<SECRET>")
        );
    }
}

fn require_docker() -> bool {
    std::env::var("AGENTS_TEST_REQUIRE_DOCKER").as_deref() == Ok("1")
}

fn test_runtime() -> String {
    std::env::var("AGENTS_TEST_RUNTIME").unwrap_or_else(|_| "runc".into())
}

/// True when no Docker engine answers (CI); fails instead under
/// `AGENTS_TEST_REQUIRE_DOCKER=1` (Lima).
fn skip_without_docker() -> bool {
    let up = Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .output()
        .is_ok_and(|o| o.status.success());
    if up {
        return false;
    }
    assert!(
        !require_docker(),
        "no Docker engine reachable but AGENTS_TEST_REQUIRE_DOCKER=1"
    );
    eprintln!("SKIPPED: no Docker engine reachable");
    true
}

/// The engine the docker CLI talks to, for the child (whose `$HOME`, and
/// so its docker CLI context, is a scratch directory): `DOCKER_HOST` when
/// set, else the current context's endpoint.
fn docker_host() -> Option<String> {
    if let Ok(h) = std::env::var("DOCKER_HOST") {
        return Some(h);
    }
    let out = Command::new("docker")
        .args([
            "context",
            "inspect",
            "--format",
            "{{.Endpoints.docker.Host}}",
        ])
        .output()
        .ok()?;
    let host = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (out.status.success() && !host.is_empty()).then_some(host)
}

fn tool_image_present() -> bool {
    Command::new("docker")
        .args(["image", "inspect", "agents-tools:dev"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

// ------------------------------------------------------------ config

/// Production-like configuration: console, shared Discord bot, LINE, the
/// sandbox runtime under test and a configured `data_dir` (the "live" data)
/// that preflight must leave alone.
fn write_config(dir: &Path, live_data: &Path, channels: bool) -> PathBuf {
    let path = dir.join("agents.toml");
    let channels = if channels {
        "[shared_bot]\nenabled = true\n[line]\nenabled = true\n"
    } else {
        ""
    };
    std::fs::write(
        &path,
        format!(
            r#"
data_dir = "{data}"
public_url = "https://agents.example.com"
[server]
listen = "127.0.0.1:18997"
client_ip_header = "CF-Connecting-IP"
[runtime_image]
image = "agents-tools:dev"
[console]
client_id = "123456789012345678"
[sandbox]
runtime = "{runtime}"
[model_provider]
kind = "anthropic"
model = "{MODEL}"
[model_provider.price]
input_per_mtok_micros = 4000000
output_per_mtok_micros = 20000000
cache_write_per_mtok_micros = 5000000
cache_read_per_mtok_micros = 200000
{channels}
"#,
            data = live_data.display(),
            runtime = test_runtime(),
        ),
    )
    .unwrap();
    path
}

/// A local listener every proxy variable of the child points at; counts
/// the connections it receives (each one is an outbound HTTP(S) attempt).
struct ProxyCounter {
    url: String,
    hits: Arc<AtomicUsize>,
}

impl ProxyCounter {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                h.fetch_add(1, Ordering::SeqCst);
                drop(conn);
            }
        });
        Self { url, hits }
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

struct Env {
    home: PathBuf,
    cwd: PathBuf,
    proxy: ProxyCounter,
}

impl Env {
    fn new(root: &Path) -> Self {
        let home = root.join("home");
        let cwd = root.join("cwd");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        Self {
            home,
            cwd,
            proxy: ProxyCounter::start(),
        }
    }

    fn command(&self, config: &Path, args: &[&str], key: u8) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentsd"));
        cmd.arg("--config").arg(config).arg("preflight").args(args);
        for k in [
            "AGENTS_CONFIG",
            "GOOGLE_CLIENT_SECRET",
            "AWS_BEARER_TOKEN_BEDROCK",
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "AWS_PROFILE",
            "OPENAI_API_KEY",
            "NO_PROXY",
            "no_proxy",
        ] {
            cmd.env_remove(k);
        }
        for k in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            cmd.env(k, &self.proxy.url);
        }
        if let Some(host) = docker_host() {
            cmd.env("DOCKER_HOST", host);
        }
        cmd.current_dir(&self.cwd)
            .env("HOME", &self.home)
            .env("NO_COLOR", "1")
            .env("RUST_LOG", "debug")
            .env("AGENTS_MASTER_KEY", key_b64(key))
            .env("AGENTS_LINK_SIGNING_KEY", LINK_KEY)
            .env("DISCORD_CLIENT_SECRET", CLIENT_SECRET)
            .env("ANTHROPIC_API_KEY", API_KEY)
            .env("DISCORD_BOT_TOKEN", SHARED_BOT_TOKEN)
            .env("LINE_CHANNEL_SECRET", LINE_SECRET)
            .env("LINE_CHANNEL_ACCESS_TOKEN", LINE_TOKEN);
        cmd
    }

    fn run(&self, config: &Path, args: &[&str], key: u8) -> Output {
        self.command(config, args, key).output().unwrap()
    }

    /// Nothing was written to `$HOME` or the working directory.
    fn assert_untouched(&self) {
        for d in [&self.home, &self.cwd] {
            let entries: Vec<_> = std::fs::read_dir(d).unwrap().collect();
            assert!(entries.is_empty(), "{} was written to", d.display());
        }
    }
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn all_output(out: &Output) -> String {
    format!("{}{}", stdout(out), String::from_utf8_lossy(&out.stderr))
}

fn line<'a>(text: &'a str, prefix: &str) -> &'a str {
    text.lines()
        .find(|l| l.starts_with(prefix))
        .unwrap_or_else(|| panic!("no `{prefix}` line in:\n{text}"))
}

// ------------------------------------------------------------ database

struct Seeded {
    tenant: agents_core::TenantId,
    agent: agents_core::AgentKey,
    schedule: agents_store::ScheduleId,
    next_run_at: DateTime<Utc>,
}

/// Tenant "acme" (encrypted with `key`): a bot, a model key, an agent with
/// Drive and Calendar credentials and a schedule that is already due.
async fn seed(store: &Store, key: &MasterKey) -> Seeded {
    let tenant = store
        .operator()
        .create_tenant("acme", "111111111111111111")
        .await
        .unwrap();
    let ts = store.tenant(tenant.id);
    ts.set_bot(
        key,
        &NewBot {
            application_id: "222222222222222222".into(),
            bot_user_id: "333333333333333333".into(),
            bot_name: "acme-bot".into(),
            token: SecretString::new(BOT_TOKEN_A),
        },
    )
    .await
    .unwrap();
    ts.set_model_key(
        key,
        &NewModelKey {
            provider: KeyProvider::Anthropic,
            key: SecretString::new(MODEL_KEY_A),
            created_by: "111111111111111111".into(),
        },
    )
    .await
    .unwrap();
    let agent = ts
        .create_agent(AgentDefinition {
            slug: AgentId::new("helper").unwrap(),
            name: "helper".into(),
            model: MODEL.into(),
            effort: Effort::Medium,
            network: NetworkMode::None,
            instructions: String::new(),
            connectors: vec![],
            resources: None,
            disabled: false,
        })
        .await
        .unwrap();
    let astore = ts.agent(agent.key).await.unwrap();
    astore
        .save_drive_credential(
            key,
            &SecretString::new(DRIVE_TOKEN_A),
            &["https://www.googleapis.com/auth/drive.file".to_owned()],
        )
        .await
        .unwrap();
    astore
        .save_calendar_credential(key, &SecretString::new(CAL_TOKEN_A))
        .await
        .unwrap();
    let next_run_at = Utc::now() - chrono::Duration::minutes(5);
    let schedule = ts
        .create_schedule(
            agent.key,
            NewSchedule {
                cron: "* * * * *".into(),
                timezone: "UTC".into(),
                prompt: "due schedule".into(),
                channel_kind: "discord".into(),
                channel_key: "444444444444444444".into(),
                next_run_at,
                created_by: "111111111111111111".into(),
            },
        )
        .await
        .unwrap();
    Seeded {
        tenant: tenant.id,
        agent: agent.key,
        schedule: schedule.id,
        next_run_at: schedule.next_run_at,
    }
}

/// A second tenant whose bot is encrypted with `key`.
async fn seed_second_tenant(store: &Store, key: &MasterKey) {
    let tenant = store
        .operator()
        .create_tenant("beta", "555555555555555555")
        .await
        .unwrap();
    store
        .tenant(tenant.id)
        .set_bot(
            key,
            &NewBot {
                application_id: "666666666666666666".into(),
                bot_user_id: "777777777777777777".into(),
                bot_name: "beta-bot".into(),
                token: SecretString::new(BOT_TOKEN_B),
            },
        )
        .await
        .unwrap();
}

/// The schedule is neither run nor advanced.
async fn assert_schedule_untouched(db_dir: &Path, seeded: &Seeded) {
    let store = Store::open(db_dir.join("agents.db")).await.unwrap();
    let ts = store.tenant(seeded.tenant);
    let schedules = ts.list_schedules(seeded.agent).await.unwrap();
    let s = schedules
        .iter()
        .find(|s| s.id == seeded.schedule)
        .expect("schedule still exists");
    assert_eq!(s.next_run_at, seeded.next_run_at, "schedule was advanced");
    assert!(!s.paused);
    let runs = ts
        .list_runs(seeded.agent, seeded.schedule, 10)
        .await
        .unwrap();
    assert!(runs.is_empty(), "schedule ran: {runs:?}");
}

type Tree = BTreeMap<PathBuf, Vec<u8>>;

/// Every file under `dir` (recursively) with its bytes, skipping `except`.
fn tree(dir: &Path, except: &[&Path]) -> Tree {
    fn walk(d: &Path, except: &[&Path], out: &mut Tree) {
        let Ok(rd) = std::fs::read_dir(d) else { return };
        for e in rd {
            let p = e.unwrap().path();
            if except.iter().any(|x| p == *x) {
                continue;
            }
            if p.is_dir() {
                walk(&p, except, out);
            } else if let Ok(bytes) = std::fs::read(&p) {
                out.insert(p, bytes);
            }
        }
    }
    let mut out = Tree::new();
    walk(dir, except, &mut out);
    out
}

/// Waits until the files under `dir` stop changing (a dropped store closes
/// its connections, and checkpoints its WAL, in the background).
fn settle(dir: &Path, except: &[&Path]) -> Tree {
    let start = Instant::now();
    let mut last = tree(dir, except);
    loop {
        std::thread::sleep(Duration::from_millis(300));
        let now = tree(dir, except);
        let no_wal = !now.keys().any(|p| p.to_string_lossy().ends_with("-wal"));
        if now == last && (no_wal || start.elapsed() > Duration::from_secs(5)) {
            return now;
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "files never settled"
        );
        last = now;
    }
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
    }
}

fn diff(before: &Tree, after: &Tree) -> Vec<String> {
    let mut d = vec![];
    for (p, b) in before {
        match after.get(p) {
            None => d.push(format!("removed {}", p.display())),
            Some(a) if a != b => d.push(format!("changed {}", p.display())),
            _ => {}
        }
    }
    for p in after.keys() {
        if !before.contains_key(p) {
            d.push(format!("created {}", p.display()));
        }
    }
    d
}

/// Runs `fut` on a runtime of its own and drops that runtime, so every
/// database connection it opened is closed (and its WAL checkpointed) when
/// this returns: a store dropped on the test's runtime may close its pooled
/// connections much later, changing files mid-test.
fn on_own_runtime<T: Send + 'static>(
    fut: impl std::future::Future<Output = T> + Send + 'static,
) -> T {
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let v = rt.block_on(fut);
        drop(rt);
        v
    })
    .join()
    .unwrap()
}

async fn current_schema_version(root: &Path) -> i64 {
    let dir = root.join("fresh-schema");
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("agents.db");
    let v = on_own_runtime(async move {
        let store = Store::open(db).await.unwrap();
        store.schema_version().await.unwrap().unwrap()
    });
    settle(&dir, &[]);
    v
}

/// A live data dir (the configured `data_dir`) and a copy of it as the
/// snapshot; both settled. Returns (live, snapshot, seeded).
async fn live_and_snapshot(root: &Path) -> (PathBuf, PathBuf, Seeded) {
    let live = root.join("live-data");
    std::fs::create_dir_all(&live).unwrap();
    let db = live.join("agents.db");
    let seeded = on_own_runtime(async move {
        let store = Store::open(db).await.unwrap();
        seed(&store, &master_key(KEY_A)).await
    });
    settle(&live, &[]);
    let snap = root.join("snapshot");
    copy_dir(&live, &snap);
    (live, snap, seeded)
}

// ------------------------------------------------------------ docker

fn docker(args: &[&str]) -> Output {
    Command::new("docker").args(args).output().unwrap()
}

fn docker_now() -> String {
    let out = docker(&["info", "--format", "{{.SystemTime}}"]);
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Container events between `since` and `until` (engine clock).
fn container_events(since: &str, until: &str) -> Vec<String> {
    let out = docker(&[
        "events",
        "--since",
        since,
        "--until",
        until,
        "--filter",
        "type=container",
        "--format",
        "{{.Action}} {{.Actor.ID}} {{index .Actor.Attributes \"name\"}}",
    ]);
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_owned)
        .filter(|l| !l.is_empty())
        // exec_* and health checks of unrelated containers are not
        // lifecycle changes.
        .filter(|l| {
            let action = l.split_whitespace().next().unwrap_or("");
            matches!(
                action,
                "create" | "start" | "destroy" | "kill" | "stop" | "die" | "remove" | "restart"
            )
        })
        .collect()
}

/// A running container labelled as managed by the instance `default`
/// (the instance an unconfigured platform uses), removed on drop.
struct Survivor {
    name: String,
}

impl Survivor {
    fn start() -> Self {
        let name = format!("acc-preflight-survivor-{}", uuid::Uuid::new_v4().simple());
        let out = docker(&[
            "run",
            "-d",
            "--name",
            &name,
            "--label",
            "agents-hosting.managed=true",
            "--label",
            "agents-hosting.instance=default",
            "--label",
            "agents-hosting.tenant-id=1",
            "--entrypoint",
            "sleep",
            "agents-tools:dev",
            "600",
        ]);
        assert!(
            out.status.success(),
            "cannot start the survivor: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Self { name }
    }

    fn running(&self) -> bool {
        let out = docker(&["inspect", "--format", "{{.State.Running}}", &self.name]);
        out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "true"
    }
}

impl Drop for Survivor {
    fn drop(&mut self) {
        let _ = docker(&["rm", "-f", &self.name]);
    }
}

// ------------------------------------------------------------ tests

/// Scenario "對 DB 快照預檢": the snapshot is migrated, every check is
/// reported, the exit code matches; nothing outside `--data-dir` changes and
/// no channel is contacted.
#[tokio::test]
async fn a_snapshot_copy_passes_and_only_the_data_dir_changes() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let env = Env::new(&root);
    let (live, snap, seeded) = live_and_snapshot(&root).await;
    let version = current_schema_version(&root).await;
    let cfg = write_config(&root, &live, true);
    let before = settle(&root, &[&snap]);

    let out = env.run(&cfg, &["--data-dir", snap.to_str().unwrap()], KEY_A);
    let text = stdout(&out);
    let all = all_output(&out);
    assert_no_secret(&all);

    assert_eq!(
        text.lines().next().unwrap(),
        format!(
            "preflight: config {}, data_dir {}",
            cfg.display(),
            snap.display()
        )
    );
    assert_eq!(line(&text, "config:"), "config: ok", "{all}");
    assert!(
        line(&text, "model credentials:").starts_with("model credentials: ok"),
        "{all}"
    );
    assert_eq!(
        line(&text, "data_dir:"),
        format!("data_dir: ok ({})", snap.display())
    );
    assert_eq!(
        line(&text, "database:"),
        format!(
            "database: ok ({}, existing, migrations applied, schema version {version})",
            snap.join("agents.db").display()
        )
    );
    for (table, n) in [
        ("tenant_bots", 1),
        ("tenant_model_keys", 1),
        ("drive_credentials", 1),
        ("calendar_credentials", 1),
    ] {
        assert_eq!(
            line(&text, &format!("decrypt {table}:")),
            format!("decrypt {table}: ok ({n} ok)")
        );
    }
    assert!(line(&text, "google connectors:").starts_with("google connectors: ok"));
    // The container checks are reported (pass or fail depends on the host).
    assert!(line(&text, "container engine:").starts_with("container engine: "));
    let last = text.lines().last().unwrap();
    assert_eq!(out.status.success(), last == "preflight: OK", "{all}");
    if !out.status.success() {
        assert_eq!(out.status.code(), Some(1), "{all}");
    }
    if require_docker() {
        assert!(out.status.success(), "{all}");
        let runtime = test_runtime();
        assert!(
            line(&text, "sandbox runtime:").starts_with(&format!("sandbox runtime: ok ({runtime}")),
            "{all}"
        );
        assert_eq!(
            line(&text, "tool image:"),
            "tool image: ok (agents-tools:dev)"
        );
        assert!(line(&text, "tool container user: ok (").ends_with(')'));
    }

    // Only the data dir changed.
    let after = tree(&root, &[&snap]);
    let changes = diff(&before, &after);
    assert!(changes.is_empty(), "outside --data-dir: {changes:?}");
    env.assert_untouched();
    assert_eq!(
        env.proxy.hits(),
        0,
        "an outbound HTTP(S) connection was made"
    );
    // Inside the data dir only the database (and its WAL / SHM) exists.
    for e in std::fs::read_dir(&snap).unwrap() {
        let name = e.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            ["agents.db", "agents.db-wal", "agents.db-shm"].contains(&name.as_str()),
            "unexpected file left in --data-dir: {name}"
        );
    }
    assert_schedule_untouched(&snap, &seeded).await;
}

/// An empty data dir: a new database is created and fully migrated there.
#[tokio::test]
async fn an_empty_data_dir_gets_a_new_migrated_database_and_relative_paths_resolve() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let env = Env::new(&root);
    let live = root.join("live-data");
    std::fs::create_dir_all(&live).unwrap();
    let cfg = write_config(&root, &live, false);
    let version = current_schema_version(&root).await;
    // `--data-dir` relative to the working directory.
    let rel = env.cwd.join("snap");
    std::fs::create_dir_all(&rel).unwrap();
    let out = env.run(&cfg, &["--data-dir", "snap"], KEY_A);
    let text = stdout(&out);
    assert_no_secret(&all_output(&out));
    assert!(
        text.lines()
            .next()
            .unwrap()
            .ends_with(&format!("data_dir {}", rel.display())),
        "{text}"
    );
    assert_eq!(
        line(&text, "database:"),
        format!(
            "database: ok ({}, new empty database, migrations applied, schema version {version})",
            rel.join("agents.db").display()
        )
    );
    for table in [
        "tenant_bots",
        "tenant_model_keys",
        "drive_credentials",
        "calendar_credentials",
    ] {
        assert_eq!(
            line(&text, &format!("decrypt {table}:")),
            format!("decrypt {table}: ok (0 ok)")
        );
    }
    let store = Store::open(rel.join("agents.db")).await.unwrap();
    assert_eq!(store.schema_version().await.unwrap(), Some(version));
    // The configured data_dir got nothing.
    assert_eq!(std::fs::read_dir(&live).unwrap().count(), 0);
}

/// Scenario "master key 不符": per-kind counts, non-zero exit, no secret.
#[tokio::test]
async fn a_wrong_master_key_fails_per_kind_without_printing_secrets() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let env = Env::new(&root);
    let (live, snap, _) = live_and_snapshot(&root).await;
    let cfg = write_config(&root, &live, true);

    // Every value encrypted with A, run with an unrelated key.
    let out = env.run(&cfg, &["--data-dir", snap.to_str().unwrap()], KEY_WRONG);
    let text = stdout(&out);
    assert_no_secret(&all_output(&out));
    assert_eq!(out.status.code(), Some(1), "{text}");
    for table in [
        "tenant_bots",
        "tenant_model_keys",
        "drive_credentials",
        "calendar_credentials",
    ] {
        assert_eq!(
            line(&text, &format!("decrypt {table}:")),
            format!(
                "decrypt {table}: FAILED: 1 of 1 cannot be decrypted with AGENTS_MASTER_KEY (0 ok)"
            ),
            "{text}"
        );
    }
    let last = text.lines().last().unwrap();
    assert!(last.starts_with("preflight: FAILED ("), "{text}");
    let n: usize = last
        .trim_start_matches("preflight: FAILED (")
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert!(n >= 4, "four decrypt checks failed: {last}");

    // Mixed: a second tenant's bot encrypted with B; run with A.
    let mixed = root.join("mixed");
    copy_dir(&snap, &mixed);
    let db = mixed.join("agents.db");
    on_own_runtime(async move {
        let store = Store::open(db).await.unwrap();
        seed_second_tenant(&store, &master_key(KEY_B)).await;
    });
    settle(&mixed, &[]);
    let out = env.run(&cfg, &["--data-dir", mixed.to_str().unwrap()], KEY_A);
    let text = stdout(&out);
    assert_no_secret(&all_output(&out));
    assert_eq!(out.status.code(), Some(1), "{text}");
    assert_eq!(
        line(&text, "decrypt tenant_bots:"),
        "decrypt tenant_bots: FAILED: 1 of 2 cannot be decrypted with AGENTS_MASTER_KEY (1 ok)"
    );
    assert_eq!(
        line(&text, "decrypt tenant_model_keys:"),
        "decrypt tenant_model_keys: ok (1 ok)"
    );
    env.assert_untouched();
    assert_eq!(env.proxy.hits(), 0);
}

/// Scenario "預檢不影響運行中的平台": a container of this instance survives,
/// the engine sees no container lifecycle event, no channel is contacted.
#[tokio::test]
async fn preflight_leaves_instance_containers_alone_and_creates_none() {
    if skip_without_docker() {
        return;
    }
    if !tool_image_present() {
        assert!(!require_docker(), "agents-tools:dev is missing");
        eprintln!("SKIPPED: agents-tools:dev not present");
        return;
    }
    let _guard = DOCKER_LOCK.lock().await;
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let env = Env::new(&root);
    let (live, snap, seeded) = live_and_snapshot(&root).await;
    let cfg = write_config(&root, &live, true);

    let survivor = Survivor::start();
    assert!(survivor.running());
    std::thread::sleep(Duration::from_millis(1100));
    let since = docker_now();
    let out = env.run(&cfg, &["--data-dir", snap.to_str().unwrap()], KEY_A);
    std::thread::sleep(Duration::from_millis(1100));
    let until = docker_now();
    let all = all_output(&out);
    assert_no_secret(&all);
    assert_eq!(
        line(&stdout(&out), "container engine:"),
        "container engine: ok"
    );
    if require_docker() {
        assert!(out.status.success(), "{all}");
    }

    assert!(
        survivor.running(),
        "the instance's container was stopped or removed"
    );
    let events = container_events(&since, &until);
    if require_docker() {
        assert!(
            events.is_empty(),
            "container events during preflight: {events:?}"
        );
    } else {
        // Shared engines (e.g. a developer Mac) run other containers; only
        // the survivor is judged.
        let ours: Vec<_> = events
            .iter()
            .filter(|e| e.contains(&survivor.name))
            .collect();
        assert!(ours.is_empty(), "{ours:?}");
    }
    assert_eq!(
        env.proxy.hits(),
        0,
        "an outbound HTTP(S) connection was made"
    );
    env.assert_untouched();
    assert_schedule_untouched(&snap, &seeded).await;
}

/// Scenario "只開 web listener": only loopback IP literals are accepted,
/// rejected before any check runs.
#[tokio::test]
async fn serve_rejects_anything_but_a_loopback_ip_before_any_check() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let env = Env::new(&root);
    let live = root.join("live-data");
    let snap = root.join("snapshot");
    std::fs::create_dir_all(&live).unwrap();
    std::fs::create_dir_all(&snap).unwrap();
    let cfg = write_config(&root, &live, true);
    for bad in [
        "0.0.0.0:8081",
        "[::]:8081",
        "10.1.2.3:0",
        "8.8.8.8:80",
        "[2001:db8::1]:8081",
    ] {
        let out = env.run(
            &cfg,
            &["--data-dir", snap.to_str().unwrap(), "--serve", bad],
            KEY_A,
        );
        let all = all_output(&out);
        assert_eq!(out.status.code(), Some(2), "{bad}: {all}");
        assert!(all.contains("loopback"), "{bad}: {all}");
        assert!(stdout(&out).is_empty(), "{bad}: a check ran:\n{all}");
        assert_no_secret(&all);
    }
    // Host names (even `localhost`) and malformed values are refused too.
    for malformed in ["localhost:8081", "127.0.0.1", "not-an-address"] {
        let out = env.run(
            &cfg,
            &["--data-dir", snap.to_str().unwrap(), "--serve", malformed],
            KEY_A,
        );
        assert_eq!(out.status.code(), Some(2), "{malformed}");
        assert!(stdout(&out).is_empty(), "{malformed}");
        assert_no_secret(&all_output(&out));
    }
    assert_eq!(std::fs::read_dir(&snap).unwrap().count(), 0);
    assert_eq!(std::fs::read_dir(&live).unwrap().count(), 0);
    env.assert_untouched();
    assert_eq!(env.proxy.hits(), 0);
}

/// Reads the child's stdout lines on a thread.
fn line_reader(child: &mut Child) -> mpsc::Receiver<String> {
    let out = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for l in BufReader::new(out).lines() {
            let Ok(l) = l else { break };
            if tx.send(l).is_err() {
                break;
            }
        }
    });
    rx
}

fn kill_term(child: &Child) {
    assert!(
        Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
}

/// Scenario "只開 web listener": on loopback the console answers until
/// SIGTERM; no channel, scheduler or container starts.
#[tokio::test]
async fn serve_on_loopback_answers_the_console_and_starts_nothing_else() {
    if skip_without_docker() {
        return;
    }
    if !tool_image_present() {
        assert!(!require_docker(), "agents-tools:dev is missing");
        eprintln!("SKIPPED: agents-tools:dev not present");
        return;
    }
    let _guard = DOCKER_LOCK.lock().await;
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let env = Env::new(&root);
    let (live, snap, seeded) = live_and_snapshot(&root).await;
    let cfg = write_config(&root, &live, true);
    let before = settle(&root, &[&snap]);

    let survivor = Survivor::start();
    std::thread::sleep(Duration::from_millis(1100));
    let since = docker_now();
    let mut child = env
        .command(
            &cfg,
            &[
                "--data-dir",
                snap.to_str().unwrap(),
                "--serve",
                "127.0.0.1:0",
            ],
            KEY_A,
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr_pipe = child.stderr.take().unwrap();
    let stderr_thread = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr_pipe.read_to_string(&mut s);
        s
    });
    let rx = line_reader(&mut child);
    let mut seen = String::new();
    let deadline = Instant::now() + Duration::from_secs(120);
    let url = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(l) => {
                seen.push_str(&l);
                seen.push('\n');
                if let Some(rest) = l.strip_prefix("serving: ") {
                    break rest.split_whitespace().next().unwrap().to_owned();
                }
            }
            Err(_) => {
                let _ = child.kill();
                let status = child.wait().unwrap();
                let err = stderr_thread.join().unwrap();
                assert_no_secret(&format!("{seen}{err}"));
                assert!(
                    !require_docker(),
                    "preflight never served ({status}):\n{seen}"
                );
                assert_eq!(status.code(), Some(1), "{seen}");
                eprintln!("SKIPPED: preflight checks failed here:\n{seen}");
                return;
            }
        }
    };
    assert!(seen.contains("\npreflight: OK\n"), "{seen}");
    assert!(url.starts_with("http://127.0.0.1:"), "{url}");
    let serving = seen.lines().last().unwrap().to_owned();
    assert!(
        serving.contains("channels, scheduler, model calls and containers are off"),
        "{serving}"
    );

    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let resp = client
        .get(format!("{url}/console/login"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    // The LINE webhook is not routed: GET is 404 (a POST-only route would
    // answer 405), and a webhook-shaped POST is treated exactly like a POST
    // to a path that does not exist (it never reaches a signature check).
    let resp = client
        .get(format!("{url}/webhooks/line"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404, "the LINE webhook must not exist");
    let mut statuses = vec![];
    for path in ["/webhooks/line", "/webhooks/acc-no-such-path"] {
        let resp = client
            .post(format!("{url}{path}"))
            .header("content-type", "application/json")
            .header("x-line-signature", "c2lnbmF0dXJl")
            .header("CF-Connecting-IP", "203.0.113.9")
            .body(r#"{"destination":"U0","events":[]}"#)
            .send()
            .await
            .unwrap();
        statuses.push(resp.status());
    }
    assert_eq!(
        statuses[0], statuses[1],
        "POST /webhooks/line is handled differently from an unknown path"
    );
    // Give a scheduler / channel that wrongly started time to act.
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(
        env.proxy.hits(),
        0,
        "an outbound HTTP(S) connection was made"
    );
    assert!(survivor.running());

    kill_term(&child);
    let status = child.wait().unwrap();
    let mut rest = String::new();
    while let Ok(l) = rx.recv_timeout(Duration::from_secs(5)) {
        rest.push_str(&l);
        rest.push('\n');
    }
    let err = stderr_thread.join().unwrap();
    assert_no_secret(&format!("{seen}{rest}{err}"));
    assert!(status.success(), "{seen}{rest}");
    assert_eq!(rest.trim_end(), "preflight: stopped", "{seen}{rest}");
    std::thread::sleep(Duration::from_millis(1100));
    let until = docker_now();

    assert!(
        survivor.running(),
        "the instance's container was stopped or removed"
    );
    let events = container_events(&since, &until);
    if require_docker() {
        assert!(
            events.is_empty(),
            "container events during serve: {events:?}"
        );
    } else {
        let ours: Vec<_> = events
            .iter()
            .filter(|e| e.contains(&survivor.name))
            .collect();
        assert!(ours.is_empty(), "{ours:?}");
    }
    assert_eq!(env.proxy.hits(), 0);
    let changes = diff(&before, &tree(&root, &[&snap]));
    assert!(changes.is_empty(), "outside --data-dir: {changes:?}");
    env.assert_untouched();
    assert_schedule_untouched(&snap, &seeded).await;
}
