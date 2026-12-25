//! gvisor-sandbox track A acceptance (independent tester, round 1):
//! the startup runtime check (tasks 1.2, design D1).
//!
//! - `check_runtime` refuses a configured runtime the engine has not
//!   registered, by exact name only (no look-alike, no fallback), with an
//!   error naming the runtime and `docs/deployment.md` "安裝 gVisor";
//! - the real `agentsd run` binary against a reachable engine without
//!   `runsc` refuses to start with the default configuration (fail-closed,
//!   no silent fallback to `runc`), never binds its listener and prints no
//!   secret;
//! - with `runtime = "runc"` it logs exactly one warning that the sandbox
//!   is not using gVisor.
//!
//! The Docker test is skipped when no engine is reachable or the engine
//! already has `runsc` registered (then "missing runsc" cannot be shown).
//! The other binary tests point Docker at a socket that does not exist.

use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use agents_core::config::ContainerRuntime;
use agentsd::app::{RuntimeCheck, check_runtime};

const MASTER_KEY: &str = "QUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUE=";
const CLIENT_SECRET: &str = "GV1-CONSOLE-CLIENT-SECRET-31aa";
const LINK_KEY: &str = "GV1-LINK-SIGNING-SECRET-42bb";
const API_KEY: &str = "sk-ant-GV1-API-KEY-SECRET-53cc";
const SECRETS: &[&str] = &[MASTER_KEY, CLIENT_SECRET, LINK_KEY, API_KEY];

const RUNC_WARNING_NEEDLE: &str = "not using gVisor";

fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| (*s).to_owned()).collect()
}

// ------------------------------------------------------------ check_runtime

#[test]
fn runsc_must_be_registered_by_its_exact_name() {
    for registered in [
        names(&[]),
        names(&["runc"]),
        names(&["io.containerd.runc.v2", "runc"]),
        names(&["runsc-debug", "runc"]),
        names(&["io.containerd.runsc.v1", "runc"]),
        names(&["RUNSC", "runc"]),
        names(&["runsc ", "runc"]),
        names(&["gvisor", "runc"]),
    ] {
        let err = check_runtime(ContainerRuntime::Runsc, &registered)
            .expect_err(&format!("runsc accepted with {registered:?}"))
            .to_string();
        assert!(err.contains("runsc"), "{err}");
        assert!(err.contains("docs/deployment.md"), "{err}");
        assert!(err.contains("安裝 gVisor"), "{err}");
    }
}

#[test]
fn registered_runsc_is_isolated_whatever_else_is_registered() {
    for registered in [
        names(&["runsc"]),
        names(&["io.containerd.runc.v2", "runc", "runsc"]),
        names(&["runsc", "runsc-debug", "kata"]),
    ] {
        assert_eq!(
            check_runtime(ContainerRuntime::Runsc, &registered).unwrap(),
            RuntimeCheck::Isolated
        );
    }
}

#[test]
fn runc_is_unisolated_and_also_must_be_registered() {
    assert_eq!(
        check_runtime(ContainerRuntime::Runc, &names(&["runc", "runsc"])).unwrap(),
        RuntimeCheck::Unisolated
    );
    assert_eq!(
        check_runtime(ContainerRuntime::Runc, &names(&["runc"])).unwrap(),
        RuntimeCheck::Unisolated
    );
    let err = check_runtime(ContainerRuntime::Runc, &names(&["runsc"]))
        .unwrap_err()
        .to_string();
    assert!(err.contains("runc"), "{err}");
}

#[test]
fn deployment_docs_have_the_section_the_error_points_to() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/deployment.md");
    let text = std::fs::read_to_string(path).unwrap();
    assert!(
        text.lines()
            .any(|l| l.starts_with('#') && l.contains("安裝 gVisor")),
        "docs/deployment.md has no \"安裝 gVisor\" heading"
    );
    assert!(text.contains("runsc install") || text.contains("daemon.json"));
    assert!(text.contains("docker info"));
}

// ---------------------------------------------------------------- binary

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn config(data: &Path, port: u16, sandbox: &str) -> String {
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
{sandbox}
"#,
        data.display()
    )
}

struct Daemon {
    child: Child,
    log: PathBuf,
    port: u16,
    _dir: tempfile::TempDir,
}

impl Daemon {
    fn spawn(sandbox: &str, docker_host: Option<&str>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let port = free_port();
        let cfg = dir.path().join("agents.toml");
        std::fs::write(&cfg, config(&data, port, sandbox)).unwrap();
        let log = dir.path().join("agentsd.log");
        let out = std::fs::File::create(&log).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentsd"));
        cmd.arg("--config").arg(&cfg).arg("run");
        for k in [
            "AGENTS_CONFIG",
            "GOOGLE_CLIENT_SECRET",
            "AWS_BEARER_TOKEN_BEDROCK",
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "AWS_PROFILE",
            "DISCORD_BOT_TOKEN",
        ] {
            cmd.env_remove(k);
        }
        if let Some(host) = docker_host {
            cmd.env("DOCKER_HOST", host);
        }
        let child = cmd
            .env("NO_COLOR", "1")
            .env("RUST_LOG", "info")
            .env("AGENTS_MASTER_KEY", MASTER_KEY)
            .env("AGENTS_LINK_SIGNING_KEY", LINK_KEY)
            .env("DISCORD_CLIENT_SECRET", CLIENT_SECRET)
            .env("ANTHROPIC_API_KEY", API_KEY)
            .stdout(Stdio::from(out.try_clone().unwrap()))
            .stderr(Stdio::from(out))
            .spawn()
            .unwrap();
        Self {
            child,
            log,
            port,
            _dir: dir,
        }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// Waits until the daemon exits (Some(success)) or logs `running`
    /// (None), whichever comes first.
    fn outcome(&mut self, limit: Duration) -> Option<bool> {
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return Some(status.success());
            }
            if self.log().contains("agentsd is running") {
                return None;
            }
            assert!(
                start.elapsed() < limit,
                "agentsd neither exited nor started:\n{}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn assert_no_secret(&self) {
        let log = self.log();
        for s in SECRETS {
            assert!(!log.contains(s), "agentsd output contains a secret:\n{log}");
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Runtimes of the local engine per the docker CLI, or None when no engine
/// is reachable.
fn engine_runtimes() -> Option<String> {
    let out = Command::new("docker")
        .args([
            "info",
            "--format",
            "{{range $k, $v := .Runtimes}}{{$k}} {{end}}",
        ])
        .output()
        .ok()?;
    // Some CLI versions (28.0.4) exit 0 with no runtimes when the engine is
    // unreachable; a real engine always has at least one.
    let runtimes = String::from_utf8_lossy(&out.stdout).into_owned();
    (out.status.success() && !runtimes.trim().is_empty()).then_some(runtimes)
}

#[test]
fn agentsd_refuses_to_start_without_runsc_and_never_falls_back() {
    let Some(runtimes) = engine_runtimes() else {
        eprintln!("skipped: no Docker engine reachable");
        return;
    };
    if runtimes.split_whitespace().any(|r| r == "runsc") {
        eprintln!("skipped: the engine has runsc registered ({runtimes})");
        return;
    }
    // Default configuration (no [sandbox]) and an explicit runsc.
    for sandbox in ["", "[sandbox]\nruntime = \"runsc\"\n"] {
        let mut d = Daemon::spawn(sandbox, None);
        let outcome = d.outcome(Duration::from_secs(60));
        let log = d.log();
        if log.contains("cannot verify the tool sandbox runtime") {
            // agentsd itself could not reach the engine the CLI reaches
            // (e.g. a non-default socket); nothing to judge here.
            eprintln!("skipped: agentsd cannot reach the engine:\n{log}");
            return;
        }
        assert_eq!(
            outcome,
            Some(false),
            "agentsd must refuse to start without runsc ({sandbox:?}):\n{log}"
        );
        assert!(log.contains("runsc"), "error names the runtime:\n{log}");
        assert!(
            log.contains("docs/deployment.md"),
            "error points to the docs:\n{log}"
        );
        assert!(
            !log.contains(RUNC_WARNING_NEEDLE),
            "no runc warning for a runsc configuration:\n{log}"
        );
        assert!(
            TcpStream::connect(("127.0.0.1", d.port)).is_err(),
            "the listener must not be up"
        );
        d.assert_no_secret();
    }
}

#[test]
fn runc_logs_exactly_one_warning() {
    let mut d = Daemon::spawn(
        "[sandbox]\nruntime = \"runc\"\n",
        Some("unix:///nonexistent/gv1-docker.sock"),
    );
    let outcome = d.outcome(Duration::from_secs(60));
    let log = d.log();
    assert_eq!(outcome, None, "agentsd must start with runc:\n{log}");
    let warnings: Vec<&str> = log
        .lines()
        .filter(|l| l.contains(RUNC_WARNING_NEEDLE))
        .collect();
    assert_eq!(warnings.len(), 1, "exactly one runc warning:\n{log}");
    assert!(warnings[0].contains("WARN"), "{}", warnings[0]);
    assert!(
        warnings[0].contains("multi-tenant") || warnings[0].contains("多租戶"),
        "the warning says runc is unsuitable for multi-tenant production: {}",
        warnings[0]
    );
    d.assert_no_secret();
}

#[test]
fn runsc_with_an_unreachable_engine_never_starts_silently() {
    let mut d = Daemon::spawn("", Some("unix:///nonexistent/gv1-docker-2.sock"));
    let outcome = d.outcome(Duration::from_secs(60));
    let log = d.log();
    assert!(
        !log.contains(RUNC_WARNING_NEEDLE),
        "runsc must not be reported as runc:\n{log}"
    );
    match outcome {
        // Refusing is fine (fail-closed).
        Some(success) => assert!(!success, "{log}"),
        // Starting is acceptable only with a visible warning that either
        // the runtime could not be verified or the sandbox is unavailable
        // (then no run can execute until a restart, which checks again).
        None => assert!(
            log.lines().any(|l| l.contains("WARN")
                && (l.contains("runsc") || l.contains("execution environment unavailable"))),
            "agentsd started without verifying runsc and without a warning:\n{log}"
        ),
    }
    d.assert_no_secret();
}
