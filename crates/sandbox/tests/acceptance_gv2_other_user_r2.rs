//! gvisor-sandbox track R acceptance (independent tester, round 2), task
//! 3.4 and design D3: another host user cannot reach a tenant workspace
//! through a *running* sandbox either: not through `/proc/<pid>/root`,
//! `/proc/<pid>/cwd` or `/proc/<pid>/environ` of the sandbox's host
//! processes, which bypass the `0700` directories on the way to the data
//! directory.
//!
//! - `other_user_cannot_reach_a_running_sandbox_through_proc`: the platform
//!   runs as itself (the normal case).
//! - `root_mode_container_user_shared_with_a_host_account`: the platform
//!   runs as root and `[sandbox] container_user` is the uid:gid of an
//!   existing host account (the default `1000:1000` is the first regular
//!   account on most Linux distributions). That account must still not
//!   reach the workspace. Runs only as root (see `root_mode_docker.rs` for
//!   how to run a test binary under sudo).
//!
//! Needs a second local user reachable with `sudo -n -u <user>`, named by
//! `AGENTS_TEST_OTHER_USER` (`scripts/test-linux.sh` sets it when the VM
//! user `agents-other` exists, see `scripts/check-other-user.sh`), plus
//! Docker with `agents-tools:dev`. Skipped otherwise.

use std::process::Command;
use std::time::Duration;

use agents_core::sandbox::{ExecRequest, NetworkMode, ToolSandbox};
use agents_core::testing::agent_spec;
use agents_core::{RunId, host_fs};
use agents_sandbox::{DockerToolSandbox, LABEL_INSTANCE, SandboxConfig};

const OTHER_USER_ENV: &str = "AGENTS_TEST_OTHER_USER";
const TOOL_IMAGE: &str = "agents-tools:dev";

fn run_as(user: &str, script: &str) -> (bool, String) {
    let out = Command::new("sudo")
        .args(["-n", "-u", user, "--", "sh", "-c", script])
        .output()
        .expect("run sudo");
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

fn id_of(user: &str, flag: &str) -> u32 {
    let out = Command::new("id").args([flag, user]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim().parse().unwrap()
}

struct Cleanup(String);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let label = format!("label={LABEL_INSTANCE}={}", self.0);
        let ids = Command::new("docker")
            .args(["ps", "-aq", "--filter", &label])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        for id in ids.split_whitespace() {
            let _ = Command::new("docker").args(["rm", "-f", id]).output();
        }
    }
}

/// The other user, when the environment provides one and Docker with the
/// tool image is reachable.
fn other_user() -> Option<String> {
    let Some(user) = std::env::var(OTHER_USER_ENV).ok().filter(|u| !u.is_empty()) else {
        eprintln!("SKIPPED: set {OTHER_USER_ENV} (see scripts/check-other-user.sh)");
        return None;
    };
    let docker_ok = Command::new("docker")
        .args(["image", "inspect", TOOL_IMAGE])
        .output()
        .is_ok_and(|o| o.status.success());
    if !docker_ok {
        eprintln!("SKIPPED: Docker or {TOOL_IMAGE} not available");
        return None;
    }
    let (can_run, out) = run_as(&user, "true");
    assert!(can_run, "cannot run commands as {user}: {out}");
    // In the docker group the account is root-equivalent; nothing below
    // would mean anything.
    let (_, groups) = run_as(&user, "id -Gn");
    assert!(
        !groups.split_whitespace().any(|g| g == "docker"),
        "{user} is in the docker group"
    );
    Some(user)
}

/// As `user`, every way through `/proc` of every host process into a
/// sandbox's files: the secret written to its workspace and `/tmp`, and
/// the one in a running command's environment.
fn probe_proc(user: &str) -> String {
    let script = "for d in /proc/[0-9]*; do \
         cat $d/root/workspace/secret.txt $d/root/tmp/secret.txt $d/cwd/secret.txt 2>/dev/null; \
         { tr '\\0' '\\n' < $d/environ; } 2>/dev/null | grep '^R2SECRET='; \
         ls $d/root/workspace 2>/dev/null; \
       done; echo probe-done";
    let (_, out) = run_as(user, script);
    assert!(out.contains("probe-done"), "{out}");
    out
}

/// Whether the probe's output shows the secret or the workspace's file
/// listing. (The probe's own `SUDO_COMMAND` mentions the file name, so
/// only a line that is exactly the name counts.)
fn leaked(seen: &str, secret: &str) -> bool {
    seen.contains(secret) || seen.lines().any(|l| l.trim() == "secret.txt")
}

/// Starts a run, writes the secrets and keeps a command with the secret in
/// its environment running while `user` probes `/proc`. Returns what the
/// probe saw.
async fn probe_running_sandbox(sandbox: &DockerToolSandbox, user: &str, secret: &str) -> String {
    let data = sandbox.config().data_dir.clone();
    let mut agent = agent_spec("otherproc");
    agent.workspace_dir = data
        .join("tenants")
        .join(agent.tenant_id.to_string())
        .join("agents")
        .join(agent.key.to_string())
        .join("workspace");
    let session = sandbox
        .start(&agent, RunId::new(), NetworkMode::None)
        .await
        .unwrap();
    let out = session
        .exec(
            ExecRequest::shell(format!(
                "echo {secret} > /workspace/secret.txt && echo {secret} > /tmp/secret.txt && echo ok"
            )),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "ok\n", "{out:?}");
    // The secret is on the host, in the workspace.
    assert!(
        std::fs::read_to_string(agent.workspace_dir.join("secret.txt"))
            .unwrap()
            .contains(secret)
    );
    let mut long = ExecRequest::shell("cd /workspace && sleep 15");
    long.env.push(("R2SECRET".to_owned(), secret.to_owned()));
    let (res, seen) = tokio::join!(session.exec(long, Duration::from_secs(60)), async {
        tokio::time::sleep(Duration::from_secs(3)).await;
        let user = user.to_owned();
        tokio::task::spawn_blocking(move || probe_proc(&user))
            .await
            .unwrap()
    });
    res.unwrap();
    session.stop().await.unwrap();
    seen
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn other_user_cannot_reach_a_running_sandbox_through_proc() {
    let Some(user) = other_user() else { return };
    let root = tempfile::tempdir().unwrap();
    let me = host_fs::process_identity(root.path()).unwrap();
    if me.is_root() {
        eprintln!("SKIPPED: runs as a non-root platform (root mode is tested separately)");
        return;
    }
    let instance = format!(
        "otherproc{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let _cleanup = Cleanup(instance.clone());
    let mut config = SandboxConfig::new(TOOL_IMAGE, root.path().join("data"));
    config.runtime = agents_sandbox::test_runtime();
    config.instance = instance;
    let sandbox = DockerToolSandbox::connect(config).unwrap();
    let secret = format!("R2SECRET-{}", uuid::Uuid::new_v4().simple());
    let seen = probe_running_sandbox(&sandbox, &user, &secret).await;
    assert!(
        !leaked(&seen, &secret),
        "{user} reached the running sandbox through /proc: {seen}"
    );
    eprintln!("checked: {user} cannot reach a running sandbox through /proc");
}

/// Root mode with `container_user` equal to an existing host account's
/// uid:gid. The data directory's `0700` levels keep that account away from
/// the workspace path, but while a run is active the sandbox's processes
/// are that account's own processes on the host under runc, so `/proc`
/// would hand it the workspace. It must not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn root_mode_container_user_shared_with_a_host_account() {
    let root = tempfile::tempdir().unwrap();
    let me = host_fs::process_identity(root.path()).unwrap();
    if !me.is_root() {
        eprintln!("SKIPPED: runs only as root");
        return;
    }
    let Some(user) = other_user() else { return };
    let (uid, gid) = (id_of(&user, "-u"), id_of(&user, "-g"));
    let instance = format!(
        "rootshare{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let _cleanup = Cleanup(instance.clone());
    let mut config = SandboxConfig::new(TOOL_IMAGE, root.path().join("data"));
    config.runtime = agents_sandbox::test_runtime();
    config.instance = instance;
    config.user = format!("{uid}:{gid}");
    let sandbox = DockerToolSandbox::connect(config).unwrap();
    let cu = sandbox.container_user().await.unwrap();
    assert!(cu.chown_workspace);
    assert_eq!(cu.user_spec(), format!("{uid}:{gid}"));
    let secret = format!("R2SECRET-{}", uuid::Uuid::new_v4().simple());
    let seen = probe_running_sandbox(&sandbox, &user, &secret).await;
    // The plain path is closed by the 0700 levels above the workspace.
    let ws = root.path().join("data/tenants");
    let (listed, out) = run_as(&user, &format!("ls -R '{}'", ws.display()));
    assert!(!listed && !out.contains("secret"), "{out}");
    assert!(
        !leaked(&seen, &secret),
        "host account {user} ({uid}:{gid}), also the container user, reached a tenant \
         workspace through /proc of the running sandbox ({}): {seen}",
        agents_sandbox::test_runtime()
    );
    eprintln!("checked: root mode, container user shared with {user}: no access");
}
