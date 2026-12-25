//! gvisor-sandbox 3.4: another, unprivileged user on the host can neither
//! list, read nor write any tenant workspace the platform created.
//!
//! Needs a second local user the test can run commands as with
//! `sudo -n -u <user>`; its name is read from `AGENTS_TEST_OTHER_USER`.
//! Without it the test is skipped. `scripts/check-other-user.sh` creates
//! such a user in the Lima VM and runs this test; `scripts/test-linux.sh`
//! sets the variable when the user `agents-other` exists in the VM.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use agents_core::sandbox::ToolSandbox;
use agents_core::testing::agent_spec;
use agents_sandbox::{DockerToolSandbox, SandboxConfig};

const OTHER_USER_ENV: &str = "AGENTS_TEST_OTHER_USER";

/// Run `script` with `sh -c` as `user`; whether it succeeded, and its
/// combined output.
fn run_as(user: &str, script: &str) -> (bool, String) {
    let out = Command::new("sudo")
        .args(["-n", "-u", user, "--", "sh", "-c", script])
        .output()
        .expect("run sudo");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

fn q(p: &Path) -> String {
    format!("'{}'", p.display().to_string().replace('\'', "'\\''"))
}

#[tokio::test]
async fn other_host_users_cannot_access_tenant_workspaces() {
    let Some(other) = std::env::var(OTHER_USER_ENV)
        .ok()
        .filter(|u| !u.trim().is_empty())
    else {
        eprintln!("SKIPPED: set {OTHER_USER_ENV} to a second local user (sudo -n -u)");
        return;
    };
    // A parent everyone can traverse, so that only the platform's own
    // permissions stand between the other user and the workspace.
    let root = tempfile::Builder::new()
        .prefix("agents-other-user-")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let data_dir = root.path().join("data");
    let sandbox = DockerToolSandbox::connect(SandboxConfig::new("unused", &data_dir)).unwrap();

    let mut agent = agent_spec("writer");
    let tenant_dir = data_dir.join("tenants").join(agent.tenant_id.to_string());
    agent.workspace_dir = tenant_dir
        .join("agents")
        .join(agent.key.to_string())
        .join("workspace");
    // The platform's own preparation (as before every run).
    sandbox.prepare_workspace(&agent).await.unwrap();
    let ws = &agent.workspace_dir;
    std::fs::write(ws.join("secret.txt"), "TENANT-SECRET").unwrap();
    std::fs::create_dir(ws.join("sub")).unwrap();
    // Even if the operator opened up data_dir itself, the levels below stay
    // closed.
    std::fs::set_permissions(&data_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

    // Positive control: the other user exists, sudo works and it can reach
    // data_dir.
    let (ok, out) = run_as(&other, &format!("ls {}", q(&data_dir)));
    assert!(ok && out.contains("tenants"), "control failed: {out}");

    let attempts = [
        format!("ls {}", q(&data_dir.join("tenants"))),
        format!("ls {}", q(&tenant_dir)),
        format!("ls {}", q(ws)),
        format!("cat {}", q(&ws.join("secret.txt"))),
        format!("touch {}", q(&ws.join("planted.txt"))),
        format!("echo x > {}", q(&ws.join("secret.txt"))),
        format!("mkdir {}", q(&ws.join("sub/x"))),
        format!("rm -f {}", q(&ws.join("secret.txt"))),
        format!("ls {}", q(&tenant_dir.join("agents"))),
    ];
    for cmd in &attempts {
        let (ok, out) = run_as(&other, cmd);
        assert!(!ok, "{other} could run `{cmd}`: {out}");
        assert!(!out.contains("TENANT-SECRET"), "{cmd}: {out}");
    }
    assert_eq!(
        std::fs::read_to_string(ws.join("secret.txt")).unwrap(),
        "TENANT-SECRET"
    );
    assert!(!ws.join("planted.txt").exists());
    assert!(!ws.join("sub/x").exists());
    eprintln!(
        "checked {} access attempts by {other}: all denied",
        attempts.len()
    );
}
