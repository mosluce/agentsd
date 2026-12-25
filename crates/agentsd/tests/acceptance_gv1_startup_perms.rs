//! gvisor-sandbox wave 1, track B acceptance (independent tester, round 1),
//! task 3.3 at startup:
//!
//! - `agentsd run` converges an existing deployment's `0777` / `0755`
//!   tenant directories to `0700` before it serves anything;
//! - a symlink planted in the layout (pointing out of data_dir) is not
//!   followed: its target keeps its mode;
//! - workspace contents keep their mode;
//! - nothing it prints contains a secret, and it leaves no stray probe
//!   file in data_dir;
//! - `agentsd::app::converge_data_permissions` (the startup step) is safe
//!   on a fresh data_dir and idempotent.

mod acc3;

use std::fs::{self, Permissions};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use acc3::*;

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

fn mode(p: &Path) -> u32 {
    fs::symlink_metadata(p).unwrap().permissions().mode() & 0o7777
}

fn mkdir(p: &Path, m: u32) {
    fs::create_dir_all(p).unwrap();
    fs::set_permissions(p, Permissions::from_mode(m)).unwrap();
}

/// An old deployment: data_dir `0700`, tenant levels `0755`, workspace
/// `0777` with agent files, plus a planted symlink out of data_dir at the
/// agent level and at the workspace level of a second agent.
struct OldDeployment {
    _root: tempfile::TempDir,
    config: PathBuf,
    data: PathBuf,
    ws: PathBuf,
    agent_file: PathBuf,
    agent_subdir: PathBuf,
    outside: PathBuf,
    outside_inner: PathBuf,
}

fn old_deployment() -> OldDeployment {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    mkdir(&data, 0o700);
    let t = data.join("tenants/t-old");
    mkdir(&data.join("tenants"), 0o755);
    mkdir(&t, 0o755);
    mkdir(&t.join("agents"), 0o755);
    mkdir(&t.join("agents/a-old"), 0o755);
    let ws = t.join("agents/a-old/workspace");
    mkdir(&ws, 0o777);
    let agent_file = ws.join("report.txt");
    fs::write(&agent_file, "r").unwrap();
    fs::set_permissions(&agent_file, Permissions::from_mode(0o666)).unwrap();
    let agent_subdir = ws.join("project");
    mkdir(&agent_subdir, 0o777);

    let outside = root.path().join("outside");
    mkdir(&outside, 0o777);
    let outside_inner = outside.join("workspace");
    mkdir(&outside_inner, 0o777);
    symlink(&outside, t.join("agents/a-link")).unwrap();
    mkdir(&t.join("agents/a-ws-link"), 0o755);
    symlink(&outside_inner, t.join("agents/a-ws-link/workspace")).unwrap();

    let config = root.path().join("agents.toml");
    fs::write(&config, config_text(&data, "", "", "")).unwrap();
    OldDeployment {
        _root: root,
        config,
        data,
        ws,
        agent_file,
        agent_subdir,
        outside,
        outside_inner,
    }
}

fn levels(ws: &Path) -> Vec<PathBuf> {
    ws.ancestors().take(5).map(Path::to_path_buf).collect()
}

/// Runs `agentsd run` until the workspace becomes private (or 20 s pass),
/// then stops it. Returns everything it printed.
fn run_daemon_until_converged(d: &OldDeployment) -> String {
    let log = d.config.with_file_name("out.log");
    let out = fs::File::create(&log).unwrap();
    let err = out.try_clone().unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentsd"));
    cmd.arg("--config").arg(&d.config).arg("run");
    for k in SECRET_VARS {
        cmd.env_remove(k);
    }
    cmd.env("AWS_CONFIG_FILE", "/nonexistent/gv1-aws-config")
        .env("AWS_SHARED_CREDENTIALS_FILE", "/nonexistent/gv1-aws-creds")
        .env("AWS_EC2_METADATA_DISABLED", "true")
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "debug")
        .env("DISCORD_CLIENT_SECRET", SECRET_DISCORD)
        .env("AGENTS_MASTER_KEY", MASTER_KEY)
        .env("AGENTS_LINK_SIGNING_KEY", SECRET_LINK)
        .env("ANTHROPIC_API_KEY", SECRET_API_KEY)
        // Keep away from the developer's Docker engine.
        .env("DOCKER_HOST", "unix:///nonexistent/gv1-docker.sock")
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err));
    let mut child = cmd.spawn().unwrap();
    let started = Instant::now();
    loop {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        if mode(&d.ws) == 0o700 && d.data.join("agents.db").exists() {
            // Give the daemon a moment past the step, then stop it.
            std::thread::sleep(Duration::from_millis(500));
            let _ = child.kill();
            let _ = child.wait();
            break;
        }
        if started.elapsed() > Duration::from_secs(20) {
            let _ = child.kill();
            let _ = child.wait();
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    fs::read_to_string(&log).unwrap()
}

#[test]
fn daemon_start_converges_old_tenant_dirs_without_following_symlinks() {
    let d = old_deployment();
    let s = run_daemon_until_converged(&d);

    for p in levels(&d.ws) {
        assert_eq!(mode(&p), 0o700, "{}:\n{s}", p.display());
    }
    let agents = d.ws.parent().unwrap().parent().unwrap();
    assert_eq!(mode(&agents.join("a-ws-link")), 0o700, "{s}");
    // Symlink targets out of data_dir are untouched.
    assert_eq!(mode(&d.outside), 0o777, "{s}");
    assert_eq!(mode(&d.outside_inner), 0o777, "{s}");
    // Workspace contents belong to the agent.
    assert_eq!(mode(&d.agent_file), 0o666);
    assert_eq!(mode(&d.agent_subdir), 0o777);
    // data_dir stays private, and the only entries are the tenant tree
    // and the database (no identity probe left behind).
    assert_eq!(mode(&d.data), 0o700);
    for e in fs::read_dir(&d.data).unwrap() {
        let name = e.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            name == "tenants" || name.starts_with("agents.db"),
            "unexpected entry {name:?} in data_dir:\n{s}"
        );
    }
    for secret in all_secrets() {
        assert!(!s.contains(secret), "secret leaked:\n{s}");
    }
}

#[test]
fn converge_step_on_a_fresh_data_dir_is_harmless_and_idempotent() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    agentsd::app::prepare_data_dir(&data).unwrap();
    agentsd::app::converge_data_permissions(&data);
    assert_eq!(fs::read_dir(&data).unwrap().count(), 0, "nothing created");
    assert_eq!(mode(&data), 0o700);

    let ws = data.join("tenants/t/agents/a/workspace");
    mkdir(&ws, 0o777);
    for p in levels(&ws) {
        fs::set_permissions(&p, Permissions::from_mode(0o775)).unwrap();
    }
    for _ in 0..2 {
        agentsd::app::converge_data_permissions(&data);
        for p in levels(&ws) {
            assert_eq!(mode(&p), 0o700, "{}", p.display());
        }
        let names: Vec<_> = fs::read_dir(&data)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["tenants"]);
    }
}

/// A data_dir the platform cannot write (no probe possible) must not make
/// the startup step panic; problems are only logged.
#[test]
fn converge_step_with_unwritable_data_dir_does_not_panic() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let ws = data.join("tenants/t/agents/a/workspace");
    mkdir(&ws, 0o777);
    fs::set_permissions(&data, Permissions::from_mode(0o500)).unwrap();
    let result = std::panic::catch_unwind(|| agentsd::app::converge_data_permissions(&data));
    fs::set_permissions(&data, Permissions::from_mode(0o700)).unwrap();
    assert!(result.is_ok());
}
