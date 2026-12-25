//! gvisor-sandbox 3.1 / 3.2 on a real Docker engine: tool containers run as
//! the platform's uid:gid, the workspace on the host is mode `0700`, and the
//! sandbox can still create, modify and delete files in `/workspace` (seen
//! by the next run). The common tools work for a uid without an
//! `/etc/passwd` entry.
//!
//! The tool image is rebuilt (cached) once per test binary so that a stale
//! local `agents-tools:dev` without `python3-pip` is replaced.
//!
//! Host-side ownership assertions are only strict on Linux: VM-based engines
//! (OrbStack, Docker Desktop on macOS) map bind mount ownership themselves.

mod common;

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Once};
use std::time::Duration;

use agents_core::sandbox::{
    ExecRequest, NetworkMode, SandboxSession, Termination, ToolExecOutput, ToolSandbox,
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
            "cannot build {TOOL_IMAGE}; run `docker build -t {TOOL_IMAGE} images/tools`"
        );
    });
}

struct Harness {
    sandbox: Arc<DockerToolSandbox>,
    data_dir: tempfile::TempDir,
    prefix: String,
}

impl Harness {
    fn new() -> Self {
        build_tool_image();
        let prefix = format!("perm{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let data_dir = tempfile::tempdir().unwrap();
        let mut config = SandboxConfig::new(TOOL_IMAGE, data_dir.path());
        config.runtime = agents_sandbox::test_runtime();
        config.network = format!("agents-perm-{prefix}");
        config.instance = prefix.clone();
        Self {
            sandbox: Arc::new(DockerToolSandbox::connect(config).unwrap()),
            data_dir,
            prefix,
        }
    }

    /// An agent laid out like the platform does it:
    /// `<data_dir>/tenants/<tenant>/agents/<agent>/workspace`.
    fn agent(&self, name: &str) -> AgentSpec {
        let mut agent = agent_spec(&format!("{}-{name}", self.prefix));
        agent.workspace_dir = self
            .data_dir
            .path()
            .join("tenants")
            .join(agent.tenant_id.to_string())
            .join("agents")
            .join(agent.key.to_string())
            .join("workspace");
        agent
    }

    async fn start(&self, agent: &AgentSpec) -> Box<dyn SandboxSession> {
        self.sandbox
            .start(agent, RunId::new(), NetworkMode::None)
            .await
            .unwrap()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let label = format!("label={LABEL_INSTANCE}={}", self.prefix);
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

fn mode(p: &Path) -> u32 {
    std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777
}

/// The sandbox creates, modifies and deletes files in a `0700` workspace;
/// the next run of the same agent sees exactly the result.
#[tokio::test]
async fn sandbox_changes_to_a_private_workspace_persist_across_runs() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("a");
    let user = h.sandbox.container_user().await.unwrap();
    assert_ne!(user.identity.uid, 0, "containers never run as root");

    let first = h.start(&a).await;
    // Every level the platform created is private.
    for p in a.workspace_dir.ancestors().take(5) {
        assert_eq!(mode(p), 0o700, "{}", p.display());
    }
    let out = ok(&sh(
        &*first,
        "id -u; id -g; \
         echo one > keep.txt && echo gone > delete.txt && mkdir -p sub/deeper && \
         echo nested > sub/deeper/n.txt && echo created",
    )
    .await);
    assert_eq!(
        out,
        format!("{}\n{}\ncreated\n", user.identity.uid, user.identity.gid)
    );
    first.stop().await.unwrap();

    let host = &a.workspace_dir;
    assert_eq!(
        std::fs::read_to_string(host.join("keep.txt")).unwrap(),
        "one\n"
    );
    if cfg!(target_os = "linux") {
        // Native engine: files belong to the platform's user (the container
        // ran as it), so the platform can manage them without privileges.
        for f in ["keep.txt", "delete.txt", "sub/deeper/n.txt"] {
            let meta = std::fs::metadata(host.join(f)).unwrap();
            assert_eq!(
                (meta.uid(), meta.gid()),
                (user.identity.uid, user.identity.gid),
                "{f}"
            );
        }
    }

    let second = h.start(&a).await;
    let out = ok(&sh(
        &*second,
        "cat keep.txt delete.txt sub/deeper/n.txt; \
         echo two >> keep.txt && rm delete.txt && rm -r sub/deeper && echo changed",
    )
    .await);
    assert_eq!(out, "one\ngone\nnested\nchanged\n");
    second.stop().await.unwrap();

    let third = h.start(&a).await;
    let out = ok(&sh(&*third, "cat keep.txt; ls -A; ls -A sub").await);
    assert_eq!(out, "one\ntwo\nkeep.txt\nsub\n");
    third.stop().await.unwrap();

    assert!(!host.join("delete.txt").exists());
    assert_eq!(mode(host), 0o700);
}

/// bash, git (commit with a configured identity), python3 and
/// `pip install --user` into `$HOME` (tmpfs) work for the container uid,
/// which has no `/etc/passwd` entry unless it happens to be 1000.
#[tokio::test]
async fn tools_work_without_a_passwd_entry() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("tools");
    let user = h.sandbox.container_user().await.unwrap();
    let session = h.start(&a).await;

    let passwd = ok(&sh(
        &*session,
        "getent passwd \"$(id -u)\" >/dev/null && echo has-entry || echo no-entry",
    )
    .await);
    if user.identity.uid != 1000 {
        assert_eq!(passwd, "no-entry\n");
    }

    // bash and a git commit in the workspace.
    let out = ok(&sh(
        &*session,
        "set -e; bash -c 'echo ${BASH_VERSION%%.*}'; \
         git config --global user.name 'Sandbox Test' && \
         git config --global user.email sandbox@example.invalid && \
         mkdir repo && cd repo && git init -q && echo hi > f && git add f && \
         git commit -q -m first && git log --format='%an <%ae> %s'",
    )
    .await);
    assert_eq!(out, "5\nSandbox Test <sandbox@example.invalid> first\n");

    // python3, and pip installing a local wheel (no network) into $HOME.
    let out = ok(&sh(
        &*session,
        r#"set -e
mkdir -p /tmp/wheel && cd /tmp/wheel
python3 - <<'PY'
import zipfile
with zipfile.ZipFile("perm_probe-0.1-py3-none-any.whl", "w") as w:
    w.writestr("perm_probe/__init__.py", "VALUE = 42\n")
    info = "perm_probe-0.1.dist-info/"
    w.writestr(info + "METADATA", "Metadata-Version: 2.1\nName: perm-probe\nVersion: 0.1\n")
    w.writestr(info + "WHEEL", "Wheel-Version: 1.0\nGenerator: test\nRoot-Is-Purelib: true\nTag: py3-none-any\n")
    w.writestr(info + "RECORD", "perm_probe/__init__.py,,\n" + info + "METADATA,,\n" + info + "WHEEL,,\n" + info + "RECORD,,\n")
PY
python3 -m pip install --user --no-index --quiet --disable-pip-version-check perm_probe-0.1-py3-none-any.whl
cd /workspace
python3 -c 'import perm_probe, site; print(perm_probe.VALUE, perm_probe.__file__.startswith(site.USER_BASE))'
echo "$HOME"
"#,
    )
    .await);
    assert_eq!(out, "42 True\n/tmp\n");
    session.stop().await.unwrap();

    // The repository is in the workspace on the host.
    assert!(a.workspace_dir.join("repo/.git").is_dir());
}

/// User-name lookups without a passwd entry (gvisor-sandbox 2.5): tools
/// that ask for the login name through the environment (`getpass`,
/// `$USER` / `$LOGNAME`) get `agent`. `whoami` / `id -un` read
/// `/etc/passwd` and can only answer when the uid has an entry there;
/// otherwise they fail cleanly (documented limitation).
#[tokio::test]
async fn user_name_lookups_without_a_passwd_entry() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new();
    let a = h.agent("names");
    let user = h.sandbox.container_user().await.unwrap();
    let session = h.start(&a).await;
    let out = ok(&sh(
        &*session,
        "echo \"$USER $LOGNAME\"; python3 -c 'import getpass; print(getpass.getuser())'",
    )
    .await);
    assert_eq!(out, "agent agent\nagent\n");
    let out = sh(&*session, "whoami").await;
    if user.identity.uid == 1000 {
        assert_eq!(ok(&out), "agent\n");
    } else {
        assert_ne!(out.exit_code, Some(0), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("whoami"),
            "{out:?}"
        );
    }
    session.stop().await.unwrap();
}
