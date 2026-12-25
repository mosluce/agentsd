//! gvisor-sandbox wave 1, track B acceptance (independent tester, round 1)
//! on a real Docker engine (runc here; runsc is covered on Lima later).
//!
//! - 3.1: tool containers run as the platform's own uid:gid (the owner of a
//!   file the test process creates in data_dir), never as root, also when
//!   `SandboxConfig::user` says root; every exec runs as that identity;
//! - 3.1 / spec "sandbox 內寫入工作目錄": in a `0700` workspace the sandbox
//!   creates, modifies, renames and deletes files and directories, and the
//!   next run of the same agent sees exactly the result; files the platform
//!   put there are readable and removable inside the sandbox;
//! - 3.2: after a run every level from `tenants` to `workspace` is still
//!   `0700`; an old `0777` workspace keeps working;
//! - 3.2: bash, git (commit with a configured identity), python3 and
//!   `pip install --user` into `$HOME` work for a uid without a passwd
//!   entry.
//!
//! Host-side ownership of files written in the sandbox is only asserted on
//! Linux: OrbStack / Docker Desktop on macOS map bind mount ownership
//! themselves.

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
            "cannot build {TOOL_IMAGE}"
        );
    });
}

struct Harness {
    sandbox: Arc<DockerToolSandbox>,
    data_dir: tempfile::TempDir,
    instance: String,
}

impl Harness {
    fn new(user: Option<&str>) -> Self {
        build_tool_image();
        let instance = format!("gv1p{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let data_dir = tempfile::tempdir().unwrap();
        let mut config = SandboxConfig::new(TOOL_IMAGE, data_dir.path());
        config.runtime = agents_sandbox::test_runtime();
        config.network = format!("agents-gv1p-{instance}");
        config.instance = instance.clone();
        if let Some(u) = user {
            config.user = u.to_owned();
        }
        Self {
            sandbox: Arc::new(DockerToolSandbox::connect(config).unwrap()),
            data_dir,
            instance,
        }
    }

    fn agent(&self, name: &str) -> AgentSpec {
        let mut agent = agent_spec(&format!("{}-{name}", self.instance));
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

    /// uid:gid of a file this (platform) process creates in data_dir.
    fn platform_identity(&self) -> (u32, u32) {
        let p = self.data_dir.path().join("gv1-owner");
        std::fs::write(&p, "x").unwrap();
        let m = std::fs::metadata(&p).unwrap();
        std::fs::remove_file(&p).unwrap();
        (m.uid(), m.gid())
    }

    fn container_ids(&self) -> Vec<String> {
        let out = Command::new("docker")
            .args([
                "ps",
                "-aq",
                "--filter",
                &format!("label={LABEL_INSTANCE}={}", self.instance),
            ])
            .output()
            .unwrap();
        text(&out.stdout)
            .split_whitespace()
            .map(str::to_owned)
            .collect()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        for id in self.container_ids() {
            let _ = Command::new("docker").args(["rm", "-f", &id]).output();
        }
        let _ = Command::new("docker")
            .args(["network", "rm", &format!("agents-gv1p-{}", self.instance)])
            .output();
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

fn assert_private_levels(ws: &Path) {
    for p in ws.ancestors().take(5) {
        assert_eq!(mode(p), 0o700, "{}", p.display());
    }
}

/// The container runs as the platform's uid:gid; `SandboxConfig::user`
/// (here even "0:0") only applies when the platform itself is root, and a
/// container never runs as uid 0.
#[tokio::test]
async fn containers_run_as_the_platform_identity_never_root() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new(Some("0:0"));
    let (uid, gid) = h.platform_identity();
    let a = h.agent("who");
    let session = h.start(&a).await;
    let out = ok(&sh(&*session, "id -u; id -g").await);
    if uid != 0 {
        assert_eq!(out, format!("{uid}\n{gid}\n"));
    }
    assert_ne!(out.lines().next().unwrap(), "0", "never root: {out}");

    // The engine was told so, not just the exec.
    let ids = h.container_ids();
    assert_eq!(ids.len(), 1, "{ids:?}");
    let inspect = Command::new("docker")
        .args(["inspect", "--format", "{{.Config.User}}", &ids[0]])
        .output()
        .unwrap();
    let user = text(&inspect.stdout).trim().to_owned();
    if uid != 0 {
        assert_eq!(user, format!("{uid}:{gid}"));
    }
    assert!(!user.is_empty() && !user.starts_with("0:") && user != "0" && user != "root");
    session.stop().await.unwrap();
}

/// Create, modify, rename and delete files and directories across runs.
#[tokio::test]
async fn workspace_changes_persist_across_runs_and_stay_private() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new(None);
    let a = h.agent("persist");

    let s1 = h.start(&a).await;
    assert_private_levels(&a.workspace_dir);
    // The platform drops a file in (as e.g. attachments are).
    std::fs::write(a.workspace_dir.join("from-platform.txt"), "p\n").unwrap();
    ok(&sh(
        &*s1,
        "set -e; test -w /workspace; cat from-platform.txt; \
         printf 'v1\\n' > a.txt; mkdir -p d/e; printf 'x\\n' > d/e/x.txt; \
         printf 'tmp\\n' > old-name.txt; chmod 600 a.txt",
    )
    .await);
    s1.stop().await.unwrap();
    assert_private_levels(&a.workspace_dir);

    let s2 = h.start(&a).await;
    ok(&sh(
        &*s2,
        "set -e; printf 'v2\\n' >> a.txt; mv old-name.txt new-name.txt; \
         rm d/e/x.txt; rmdir d/e; rm from-platform.txt; touch d/kept",
    )
    .await);
    s2.stop().await.unwrap();

    let s3 = h.start(&a).await;
    let out = ok(&sh(&*s3, "cat a.txt new-name.txt; ls -A | sort; ls -A d").await);
    assert_eq!(out, "v1\nv2\ntmp\na.txt\nd\nnew-name.txt\nkept\n");
    s3.stop().await.unwrap();

    // The platform can still read and clean up what the sandbox wrote.
    let ws = &a.workspace_dir;
    assert_eq!(
        std::fs::read_to_string(ws.join("a.txt")).unwrap(),
        "v1\nv2\n"
    );
    if cfg!(target_os = "linux") {
        let (uid, gid) = h.platform_identity();
        for f in ["a.txt", "new-name.txt", "d", "d/kept"] {
            let m = std::fs::metadata(ws.join(f)).unwrap();
            assert_eq!((m.uid(), m.gid()), (uid, gid), "{f}");
        }
    }
    std::fs::remove_dir_all(ws.join("d")).unwrap();
    assert_private_levels(ws);
}

/// A workspace left `0777` by an earlier version (and not yet converged)
/// still works for the sandbox.
#[tokio::test]
async fn old_world_writable_workspace_still_works() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new(None);
    let a = h.agent("old");
    std::fs::create_dir_all(&a.workspace_dir).unwrap();
    std::fs::set_permissions(&a.workspace_dir, std::fs::Permissions::from_mode(0o777)).unwrap();
    std::fs::write(a.workspace_dir.join("old.txt"), "old\n").unwrap();
    let s = h.start(&a).await;
    let out = ok(&sh(&*s, "cat old.txt; echo new > new.txt; cat new.txt").await);
    assert_eq!(out, "old\nnew\n");
    s.stop().await.unwrap();
}

/// Tools for a uid without an /etc/passwd entry.
#[tokio::test]
async fn bash_git_python_and_pip_user_work_without_passwd_entry() {
    if common::skip_without_docker() {
        return;
    }
    let h = Harness::new(None);
    let a = h.agent("tools");
    let s = h.start(&a).await;

    // Basic shell behaviour with no passwd entry.
    let out = ok(&sh(
        &*s,
        "set -e; cd ~ && pwd; touch ~/probe && rm ~/probe; cd /workspace; \
         id >/dev/null; ls -la /workspace >/dev/null; echo shell-ok",
    )
    .await);
    assert!(out.ends_with("shell-ok\n"), "{out}");
    let home = out.lines().next().unwrap().to_owned();
    assert!(!home.is_empty() && home != "/", "HOME {home:?}");

    // git: commit with a configured identity, then status / log / branch.
    let out = ok(&sh(
        &*s,
        "set -e; git config --global user.name 'Acc Tester'; \
         git config --global user.email acc@example.invalid; \
         git init -q proj; cd proj; echo a > a; git add a; git commit -q -m one; \
         echo b >> a; git commit -qam two; git checkout -q -b feat; \
         git log --format='%an|%ae|%s'; git status --porcelain | wc -l",
    )
    .await);
    assert_eq!(
        out.split_whitespace().collect::<Vec<_>>(),
        [
            "Acc",
            "Tester|acc@example.invalid|two",
            "Acc",
            "Tester|acc@example.invalid|one",
            "0"
        ]
    );

    // git in a later run: the repo in the workspace is still usable, the
    // (tmpfs) global config is not, and a per-repo identity works.
    s.stop().await.unwrap();
    let s = h.start(&a).await;
    let out = ok(&sh(
        &*s,
        "set -e; cd proj; git config user.name 'Repo Id'; \
         git config user.email repo@example.invalid; echo c >> a; \
         git commit -qam three; git log -1 --format='%an|%s'; git rev-list --count HEAD",
    )
    .await);
    assert_eq!(out, "Repo Id|three\n3\n");

    // python3 and pip --user from a local wheel (no network).
    let out = ok(&sh(
        &*s,
        r#"set -e
w=$(mktemp -d)
python3 - "$w" <<'PY'
import sys, zipfile, os
p = os.path.join(sys.argv[1], "gv1_probe-1.0-py3-none-any.whl")
with zipfile.ZipFile(p, "w") as z:
    z.writestr("gv1_probe/__init__.py", "def f():\n    return 'gv1'\n")
    i = "gv1_probe-1.0.dist-info/"
    z.writestr(i + "METADATA", "Metadata-Version: 2.1\nName: gv1-probe\nVersion: 1.0\n")
    z.writestr(i + "WHEEL", "Wheel-Version: 1.0\nGenerator: t\nRoot-Is-Purelib: true\nTag: py3-none-any\n")
    z.writestr(i + "RECORD", "gv1_probe/__init__.py,,\n" + i + "METADATA,,\n" + i + "WHEEL,,\n" + i + "RECORD,,\n")
PY
python3 -m pip install --user --no-index --quiet --disable-pip-version-check "$w"/gv1_probe-1.0-py3-none-any.whl
python3 -c 'import gv1_probe, os; print(gv1_probe.f(), gv1_probe.__file__.startswith(os.environ["HOME"]))'
python3 -c 'import os; print(os.getuid() != 0)'
"#,
    )
    .await);
    assert_eq!(out, "gv1 True\nTrue\n");
    s.stop().await.unwrap();
    assert_private_levels(&a.workspace_dir);
}
