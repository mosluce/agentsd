//! gvisor-sandbox track R acceptance (independent tester, round 1), task
//! 3.4: another unprivileged host user cannot list, read or write tenant
//! data, even after a real sandbox run in which the agent deliberately
//! made its files and directories world-readable and world-writable.
//!
//! Needs a second local user reachable with `sudo -n -u <user>`, named by
//! `AGENTS_TEST_OTHER_USER` (`scripts/test-linux.sh` sets it when the VM
//! user `agents-other` exists, see `scripts/check-other-user.sh`), plus
//! Docker with `agents-tools:dev`. Skipped otherwise.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use agents_core::RunId;
use agents_core::sandbox::{ExecRequest, NetworkMode, ToolSandbox};
use agents_core::testing::agent_spec;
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

fn q(p: &Path) -> String {
    format!("'{}'", p.display().to_string().replace('\'', "'\\''"))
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

#[tokio::test]
async fn other_user_cannot_reach_files_the_agent_opened_up() {
    let Some(other) = std::env::var(OTHER_USER_ENV)
        .ok()
        .filter(|u| !u.trim().is_empty())
    else {
        eprintln!("SKIPPED: set {OTHER_USER_ENV} to a second local user (sudo -n -u)");
        return;
    };
    let image_ok = Command::new("docker")
        .args(["image", "inspect", TOOL_IMAGE])
        .output()
        .is_ok_and(|o| o.status.success());
    if !image_ok {
        eprintln!("SKIPPED: {TOOL_IMAGE} not available");
        return;
    }
    let root = tempfile::Builder::new()
        .prefix("agents-gv2-other-")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let data_dir = root.path().join("data");
    let instance = format!("gv2o{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
    let _cleanup = Cleanup(instance.clone());
    let mut config = SandboxConfig::new(TOOL_IMAGE, &data_dir);
    config.runtime = agents_sandbox::test_runtime();
    config.instance = instance.clone();
    let sandbox = DockerToolSandbox::connect(config).unwrap();

    let mut agent = agent_spec(&instance);
    let tenant_dir = data_dir.join("tenants").join(agent.tenant_id.to_string());
    agent.workspace_dir = tenant_dir
        .join("agents")
        .join(agent.key.to_string())
        .join("workspace");
    let session = sandbox
        .start(&agent, RunId::new(), NetworkMode::None)
        .await
        .unwrap();
    // The agent tries to open its workspace up to everyone.
    let out = session
        .exec(
            ExecRequest::shell(
                "umask 000; echo AGENT-SECRET > /workspace/open.txt; chmod 666 /workspace/open.txt; \
                 mkdir -p /workspace/pub/deep; chmod -R 777 /workspace/pub; \
                 echo AGENT-SECRET > /workspace/pub/deep/s.txt; chmod 666 /workspace/pub/deep/s.txt; \
                 chmod 777 /workspace 2>/dev/null; true",
            ),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    assert_eq!(out.exit_code, Some(0), "{out:?}");
    session.stop().await.unwrap();
    // The platform prepares the workspace again for the next run.
    sandbox.prepare_workspace(&agent).await.unwrap();
    // The operator even opened up data_dir.
    std::fs::set_permissions(&data_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

    let (ok, out) = run_as(&other, &format!("ls {}", q(&data_dir)));
    assert!(ok && out.contains("tenants"), "control failed: {out}");

    let ws = &agent.workspace_dir;
    let attempts = [
        format!("ls {}", q(&tenant_dir)),
        format!("ls {}", q(ws)),
        format!("cat {}", q(&ws.join("open.txt"))),
        format!("cat {}", q(&ws.join("pub/deep/s.txt"))),
        format!("ls {}", q(&ws.join("pub"))),
        format!("echo x > {}", q(&ws.join("pub/deep/s.txt"))),
        format!("touch {}", q(&ws.join("pub/planted"))),
        format!("find {} -type f", q(&data_dir.join("tenants"))),
        format!("grep -r AGENT-SECRET {}", q(&data_dir)),
    ];
    for cmd in &attempts {
        let (ok, out) = run_as(&other, cmd);
        assert!(!out.contains("AGENT-SECRET"), "{cmd}: {out}");
        // Error messages name the path tried; any other line naming a
        // tenant file means it was listed.
        let listed = out
            .lines()
            .filter(|l| !l.contains("Permission denied"))
            .any(|l| l.contains("open.txt") || l.contains("s.txt"));
        assert!(!listed, "{cmd}: {out}");
        if !cmd.starts_with("find") && !cmd.starts_with("grep") {
            assert!(!ok, "{other} could run `{cmd}`: {out}");
        }
    }
    assert!(!ws.join("pub/planted").exists());
    assert_eq!(
        std::fs::read_to_string(ws.join("pub/deep/s.txt")).unwrap(),
        "AGENT-SECRET\n"
    );
    let mode = std::fs::metadata(ws).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        mode & 0o077,
        0,
        "workspace mode {mode:o} after the next prepare"
    );
}
