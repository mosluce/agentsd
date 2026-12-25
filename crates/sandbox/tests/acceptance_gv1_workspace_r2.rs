//! gvisor-sandbox wave 1, track B acceptance (independent tester, round 2).
//!
//! Black-box checks of design D3 / tasks 3.1-3.2 through the public
//! `DockerToolSandbox` API:
//!
//! - 3.1 the container identity is the platform's own uid:gid whatever
//!   `SandboxConfig::user` says (it only applies when the platform is root),
//!   is determined consistently under concurrency, and leaves no probe file;
//! - 3.1 fail closed: when the platform's identity cannot be determined
//!   (data_dir unusable) no container is created and the run reports the
//!   execution environment unavailable; there is no silent fallback to a
//!   default uid; once data_dir is usable again, runs work (the failure is
//!   not cached);
//! - 3.2 the sandbox owning `/workspace` can change the mode of the mount
//!   point itself, but never of the `0700` levels above it on the host;
//! - spec "sandbox 內寫入工作目錄": changes survive a platform restart (a new
//!   `DockerToolSandbox` over the same data_dir), and files the sandbox
//!   made read-only or left in read-only directories can still be changed
//!   by the next run.
//!
//! Host-side ownership is asserted only on Linux: OrbStack / Docker Desktop
//! on macOS map bind mount ownership themselves. Tests that need a
//! non-root platform skip themselves when run as root.

mod common;

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Once};
use std::time::Duration;

use agents_core::sandbox::{
    ExecRequest, NetworkMode, SandboxError, SandboxSession, Termination, ToolExecOutput,
    ToolSandbox,
};
use agents_core::testing::agent_spec;
use agents_core::{AgentSpec, RunId};
use agents_sandbox::{DockerToolSandbox, LABEL_INSTANCE, SandboxConfig};
use common::text;

const TOOL_IMAGE: &str = "agents-tools:dev";
const EXEC_TIMEOUT: Duration = Duration::from_secs(120);

fn build_tool_image() {
    static BUILD: Once = Once::new();
    BUILD.call_once(|| {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../images/tools");
        let status = Command::new("docker")
            .args(["build", "-q", "-t", TOOL_IMAGE])
            .arg(&dir)
            .stdout(std::process::Stdio::null())
            .status();
        assert!(
            status.is_ok_and(|s| s.success()),
            "cannot build {TOOL_IMAGE}"
        );
    });
}

fn new_instance() -> String {
    format!("gv1r2{}", &uuid::Uuid::new_v4().simple().to_string()[..10])
}

fn config(instance: &str, data_dir: &Path, user: Option<&str>) -> SandboxConfig {
    let mut config = SandboxConfig::new(TOOL_IMAGE, data_dir);
    config.runtime = agents_sandbox::test_runtime();
    config.network = format!("agents-{instance}");
    config.instance = instance.to_owned();
    if let Some(u) = user {
        config.user = u.to_owned();
    }
    config
}

fn agent_in(data_dir: &Path, instance: &str, name: &str) -> AgentSpec {
    let mut agent = agent_spec(&format!("{instance}-{name}"));
    agent.workspace_dir = data_dir
        .join("tenants")
        .join(agent.tenant_id.to_string())
        .join("agents")
        .join(agent.key.to_string())
        .join("workspace");
    agent
}

fn containers_of(instance: &str) -> Vec<String> {
    let out = Command::new("docker")
        .args([
            "ps",
            "-aq",
            "--filter",
            &format!("label={LABEL_INSTANCE}={instance}"),
        ])
        .output()
        .unwrap();
    text(&out.stdout)
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

/// Removes every container and the network of one instance on drop.
struct Cleanup(String);

impl Drop for Cleanup {
    fn drop(&mut self) {
        for id in containers_of(&self.0) {
            let _ = Command::new("docker").args(["rm", "-f", &id]).output();
        }
        let _ = Command::new("docker")
            .args(["network", "rm", &format!("agents-{}", self.0)])
            .output();
    }
}

/// uid:gid of a file this process creates in `dir`, and whether it is root.
fn my_identity(dir: &Path) -> (u32, u32) {
    let p = dir.join(format!("owner-{}", uuid::Uuid::new_v4().simple()));
    std::fs::write(&p, "x").unwrap();
    let m = std::fs::metadata(&p).unwrap();
    std::fs::remove_file(&p).unwrap();
    (m.uid(), m.gid())
}

fn mode(p: &Path) -> u32 {
    std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777
}

fn entries(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

async fn sh(session: &dyn SandboxSession, script: &str) -> ToolExecOutput {
    session
        .exec(ExecRequest::shell(script), EXEC_TIMEOUT)
        .await
        .unwrap()
}

fn ok(out: &ToolExecOutput) -> String {
    assert_eq!(
        (out.termination, out.exit_code),
        (Termination::Exited, Some(0)),
        "stdout: {}\nstderr: {}",
        text(&out.stdout),
        text(&out.stderr)
    );
    text(&out.stdout)
}

// ---------------------------------------------------------------------------
// Identity (no container needed)
// ---------------------------------------------------------------------------

/// 3.1: a non-root platform always runs containers as itself; the
/// configured user (valid, root, symbolic or garbage) is irrelevant and
/// never turns into an error or a different identity.
#[tokio::test]
async fn configured_user_never_overrides_a_non_root_platform_identity() {
    if common::skip_without_docker() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let (uid, gid) = my_identity(root.path());
    if uid == 0 {
        eprintln!("skipped: running as root");
        return;
    }
    for user in ["1000:1000", "0:0", "0", "root", "agent", "", "1:2:3", "x:y"] {
        let data = root.path().join(format!("d{}", user.len()));
        let _ = std::fs::remove_dir_all(&data);
        let sandbox =
            DockerToolSandbox::connect(config(&new_instance(), &data, Some(user))).unwrap();
        let u = sandbox.container_user().await.unwrap();
        assert_eq!(
            (u.identity.uid, u.identity.gid),
            (uid, gid),
            "user {user:?}"
        );
        assert_eq!(u.user_spec(), format!("{uid}:{gid}"), "user {user:?}");
        assert!(!u.chown_workspace, "user {user:?}");
        // data_dir created private, no probe left behind.
        assert_eq!(mode(&data), 0o700);
        assert!(entries(&data).is_empty(), "{:?}", entries(&data));
    }
}

/// 3.1: many concurrent first runs agree on the identity and leave no
/// probe files in data_dir.
#[tokio::test]
async fn concurrent_identity_resolution_is_consistent_and_clean() {
    if common::skip_without_docker() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let sandbox =
        Arc::new(DockerToolSandbox::connect(config(&new_instance(), &data, None)).unwrap());
    let mut tasks = Vec::new();
    for _ in 0..32 {
        let s = sandbox.clone();
        tasks.push(tokio::spawn(
            async move { s.container_user().await.unwrap() },
        ));
    }
    let mut seen = Vec::new();
    for t in tasks {
        seen.push(t.await.unwrap());
    }
    assert!(seen.windows(2).all(|w| w[0] == w[1]), "{seen:?}");
    assert!(entries(&data).is_empty(), "{:?}", entries(&data));

    // Many independent probes in the same directory, concurrently.
    let mut handles = Vec::new();
    for _ in 0..32 {
        let d = data.clone();
        handles.push(std::thread::spawn(move || {
            agents_core::host_fs::process_identity(&d).unwrap()
        }));
    }
    let ids: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert!(ids.windows(2).all(|w| w[0] == w[1]));
    assert!(entries(&data).is_empty(), "{:?}", entries(&data));
}

/// 3.1 fail closed: data_dir is a regular file. The identity cannot be
/// determined: an error, the run is "unavailable", and no container exists.
#[tokio::test]
async fn data_dir_that_is_a_file_fails_closed_without_a_container() {
    if common::skip_without_docker() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    std::fs::write(&data, "not a directory").unwrap();
    let instance = new_instance();
    let _cleanup = Cleanup(instance.clone());
    let sandbox = DockerToolSandbox::connect(config(&instance, &data, None)).unwrap();

    assert!(sandbox.container_user().await.is_err());
    let agent = agent_in(&root.path().join("elsewhere"), &instance, "file");
    let err = sandbox
        .start(&agent, RunId::new(), NetworkMode::None)
        .await
        .err()
        .expect("start must fail when the platform identity is unknown");
    assert!(matches!(err, SandboxError::Unavailable(_)), "{err:?}");
    assert!(containers_of(&instance).is_empty());
    // The workspace was not created either.
    assert!(!agent.workspace_dir.exists());
    assert_eq!(std::fs::read_to_string(&data).unwrap(), "not a directory");
}

/// 3.1 fail closed, then recovery: a data_dir the platform cannot write
/// (no probe possible) fails the run without a container and without a
/// fallback identity; after the operator fixes the mode the same sandbox
/// works (a transient failure is not cached).
#[tokio::test]
async fn unwritable_data_dir_fails_closed_then_recovers() {
    if common::skip_without_docker() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let (uid, _) = my_identity(root.path());
    if uid == 0 {
        eprintln!("skipped: running as root");
        return;
    }
    build_tool_image();
    let instance = new_instance();
    let _cleanup = Cleanup(instance.clone());
    let sandbox = DockerToolSandbox::connect(config(&instance, &data, None)).unwrap();
    std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o500)).unwrap();

    let agent = agent_in(&data, &instance, "ro");
    let result = sandbox.start(&agent, RunId::new(), NetworkMode::None).await;
    std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
    let err = result
        .err()
        .expect("start must fail when no probe file can be created");
    assert!(matches!(err, SandboxError::Unavailable(_)), "{err:?}");
    assert!(containers_of(&instance).is_empty());
    assert!(entries(&data).is_empty(), "{:?}", entries(&data));

    let session = sandbox
        .start(&agent, RunId::new(), NetworkMode::None)
        .await
        .expect("works again once data_dir is writable");
    let out = ok(&sh(&*session, "id -u").await);
    assert_eq!(out.trim(), uid.to_string());
    session.stop().await.unwrap();
}

// ---------------------------------------------------------------------------
// Docker
// ---------------------------------------------------------------------------

/// 3.2: the sandbox owns `/workspace` and may chmod it, but the host levels
/// above it (tenant, agents, agent, tenants) stay `0700`, so the workspace
/// is still unreachable for other host users. The sandbox cannot reach the
/// parent directories at all.
#[tokio::test]
async fn sandbox_cannot_open_up_the_levels_above_its_workspace() {
    if common::skip_without_docker() {
        return;
    }
    build_tool_image();
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let instance = new_instance();
    let _cleanup = Cleanup(instance.clone());
    let sandbox = DockerToolSandbox::connect(config(&instance, &data, None)).unwrap();
    let agent = agent_in(&data, &instance, "chmod");

    let s = sandbox
        .start(&agent, RunId::new(), NetworkMode::None)
        .await
        .unwrap();
    let out = sh(
        &*s,
        "chmod 777 /workspace; chmod 777 /workspace/.. 2>/dev/null; \
         chmod 777 /workspace/../.. 2>/dev/null; ls -A /workspace/.. ; true",
    )
    .await;
    // `/workspace/..` inside the container is the container's `/`, not the
    // host agent directory: the agent's sibling directories never show up.
    let listing = text(&out.stdout);
    assert!(!listing.contains("tenants"), "{listing}");
    s.stop().await.unwrap();

    let agent_dir = agent.workspace_dir.parent().unwrap();
    for p in agent_dir.ancestors().take(4) {
        assert_eq!(mode(p), 0o700, "{}", p.display());
    }
}

/// Spec "sandbox 內寫入工作目錄" across a platform restart: a new
/// `DockerToolSandbox` over the same data_dir runs as the same identity and
/// can read, modify and delete everything the earlier one created,
/// including files and directories the agent made read-only.
#[tokio::test]
async fn workspace_survives_a_platform_restart_and_read_only_entries_stay_manageable() {
    if common::skip_without_docker() {
        return;
    }
    build_tool_image();
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let instance = new_instance();
    let _cleanup = Cleanup(instance.clone());
    let agent = agent_in(&data, &instance, "restart");

    {
        let first = DockerToolSandbox::connect(config(&instance, &data, None)).unwrap();
        let s = first
            .start(&agent, RunId::new(), NetworkMode::None)
            .await
            .unwrap();
        ok(&sh(
            &*s,
            "set -e; mkdir -p ro/sub; echo keep > ro/sub/f; echo r > ro.txt; \
             chmod 400 ro.txt; chmod 500 ro/sub; chmod 500 ro",
        )
        .await);
        s.stop().await.unwrap();
    }

    let second = DockerToolSandbox::connect(config(&instance, &data, None)).unwrap();
    let first_user = DockerToolSandbox::connect(config(&instance, &data, None))
        .unwrap()
        .container_user()
        .await
        .unwrap();
    assert_eq!(second.container_user().await.unwrap(), first_user);
    let s = second
        .start(&agent, RunId::new(), NetworkMode::None)
        .await
        .unwrap();
    let out = ok(&sh(
        &*s,
        "set -e; cat ro.txt ro/sub/f; chmod 600 ro.txt; echo w >> ro.txt; \
         chmod -R u+w ro; rm -r ro; cat ro.txt; ls -A",
    )
    .await);
    assert_eq!(out, "r\nkeep\nr\nw\nro.txt\n");
    s.stop().await.unwrap();

    if cfg!(target_os = "linux") {
        let (uid, gid) = my_identity(root.path());
        if uid != 0 {
            let m = std::fs::metadata(agent.workspace_dir.join("ro.txt")).unwrap();
            assert_eq!((m.uid(), m.gid()), (uid, gid));
        }
    }
    for p in agent.workspace_dir.ancestors().take(5) {
        assert_eq!(mode(p), 0o700, "{}", p.display());
    }
}
