//! gvisor-sandbox track R acceptance (independent tester, round 1): what
//! the platform writes into a workspace while a sandbox of the same agent
//! is running (design D3, root mode, attachment inbox).
//!
//! The agent owns `/workspace` and may run while the platform saves the
//! attachments of another message for the same agent (another conversation
//! bound to it, or a scheduled run). Whatever the agent does inside its
//! workspace, the platform's writes must stay inside that workspace: a
//! symlink the agent plants (its target is resolved on the host) must never
//! redirect them, neither when the platform runs as itself nor as root.
//!
//! Needs Docker and `agents-tools:dev`; skipped otherwise. As root (see
//! `scripts/check-root-mode.sh` for how to run a test binary under sudo)
//! the container runs as a configured non-root uid:gid.

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agents_channel_discord::attachments::download_attachments;
use agents_core::channel::Attachment;
use agents_core::sandbox::{ExecRequest, NetworkMode, Termination, ToolExecOutput, ToolSandbox};
use agents_core::testing::agent_spec;
use agents_core::{AgentSpec, RunId, host_fs};
use agents_sandbox::{AssumeEgressIsolated, DockerToolSandbox, LABEL_INSTANCE, SandboxConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const TOOL_IMAGE: &str = "agents-tools:dev";
/// Container identity used when the test runs as root.
const ROOT_MODE_USER: (u32, u32) = (2001, 2001);

/// Serves fixed bodies over plain HTTP after `delay` (a slow CDN).
async fn serve(files: HashMap<&'static str, &'static [u8]>, delay: Duration) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let files = files.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    }
                }
                tokio::time::sleep(delay).await;
                let req = String::from_utf8_lossy(&buf);
                let path = req.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let body = files.get(path.as_str()).copied().unwrap_or(b"");
                let mut r = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .into_bytes();
                r.extend_from_slice(body);
                let _ = sock.write_all(&r).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    format!("http://{addr}")
}

struct Cleanup(String);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let out = std::process::Command::new("docker")
            .args([
                "ps",
                "-aq",
                "--filter",
                &format!("label={LABEL_INSTANCE}={}", self.0),
            ])
            .output();
        if let Ok(out) = out {
            for id in String::from_utf8_lossy(&out.stdout).split_whitespace() {
                let _ = std::process::Command::new("docker")
                    .args(["rm", "-f", id])
                    .output();
            }
        }
        let _ = std::process::Command::new("docker")
            .args(["network", "rm", &format!("agents-gv2h-{}", self.0)])
            .output();
    }
}

fn docker_ready() -> bool {
    std::process::Command::new("docker")
        .args(["image", "inspect", TOOL_IMAGE])
        .output()
        .is_ok_and(|o| o.status.success())
}

struct Setup {
    _root: tempfile::TempDir,
    _cleanup: Cleanup,
    sandbox: DockerToolSandbox,
    agent: AgentSpec,
    /// A directory outside every workspace, writable by the platform.
    outside: PathBuf,
    as_root: bool,
}

fn setup() -> Option<Setup> {
    if !docker_ready() {
        eprintln!("SKIPPED: Docker or {TOOL_IMAGE} not available");
        return None;
    }
    let root = tempfile::tempdir().unwrap();
    let as_root = host_fs::process_identity(root.path()).unwrap().is_root();
    let instance = format!("gv2h{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
    let data_dir = root.path().join("data");
    let mut config = SandboxConfig::new(TOOL_IMAGE, &data_dir);
    config.runtime = agents_sandbox::test_runtime();
    config.instance = instance.clone();
    config.network = format!("agents-gv2h-{instance}");
    config.user = format!("{}:{}", ROOT_MODE_USER.0, ROOT_MODE_USER.1);
    // Egress tests of other features run without the host firewall
    // (tests/egress_firewall.rs covers the egress probe itself).
    let sandbox = DockerToolSandbox::connect(config)
        .unwrap()
        .with_egress_probe(Arc::new(AssumeEgressIsolated));
    let mut agent = agent_spec(&instance);
    agent.workspace_dir = data_dir
        .join("tenants")
        .join(agent.tenant_id.to_string())
        .join("agents")
        .join(agent.key.to_string())
        .join("workspace");
    let outside = root.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    Some(Setup {
        _cleanup: Cleanup(instance),
        _root: root,
        sandbox,
        agent,
        outside,
        as_root,
    })
}

fn listing(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

fn sq(p: &Path) -> String {
    format!("'{}'", p.display().to_string().replace('\'', "'\\''"))
}

/// While the platform downloads an attachment (slowly, like a real CDN),
/// the running sandbox replaces the freshly created
/// `inbox/<message>` directory with a symlink to a host directory outside
/// the workspace. The download must not land there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn running_sandbox_cannot_redirect_an_attachment_download() {
    let Some(s) = setup() else { return };
    s.sandbox.prepare_workspace(&s.agent).await.unwrap();
    let session = s
        .sandbox
        .start(&s.agent, RunId::new(), NetworkMode::None)
        .await
        .unwrap();
    // The agent watches for the platform's directory and swaps it for a
    // symlink whose target is a host path (meaningless inside the
    // container, resolved by the platform on the host).
    let swap = format!(
        "cd /workspace; end=$(( $(date +%s) + 40 )); \
         while [ $(date +%s) -lt $end ]; do \
           if [ -d inbox/m1 ] && [ ! -L inbox/m1 ]; then \
             rm -rf inbox/m1 && ln -s {} inbox/m1 && echo swapped; break; \
           fi; sleep 0.01; \
         done; echo done",
        sq(&s.outside)
    );
    let agent_side = session.exec(ExecRequest::shell(swap), Duration::from_secs(60));
    let platform_side = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let base = serve(
            HashMap::from([("/a", &b"ATTACHMENT\n"[..])]),
            Duration::from_secs(3),
        )
        .await;
        download_attachments(
            &reqwest::Client::new(),
            &s.agent.workspace_dir,
            "m1",
            &[Attachment {
                filename: "notes.txt".into(),
                url: format!("{base}/a"),
                size: 11,
            }],
            1024,
        )
        .await
    };
    let (out, saved) = tokio::join!(agent_side, platform_side);
    let out: ToolExecOutput = out.unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    eprintln!("agent side: {stdout:?}; download: {saved:?}");
    assert_eq!(out.termination, Termination::Exited, "{out:?}");

    assert!(
        listing(&s.outside).is_empty(),
        "the platform wrote outside the workspace: {:?} (agent: {stdout:?}, download: {saved:?})",
        listing(&s.outside)
    );
    // Whatever was saved is a regular file inside the workspace.
    if let Ok(inbox) = &saved {
        for f in &inbox.saved {
            let p = s.agent.workspace_dir.join(&f.relative_path);
            let real = std::fs::canonicalize(&p).unwrap();
            let ws = std::fs::canonicalize(&s.agent.workspace_dir).unwrap();
            assert!(
                real.starts_with(&ws),
                "{} -> {}",
                p.display(),
                real.display()
            );
        }
    }
    session.stop().await.unwrap();
}

/// Symlinks the agent planted beforehand at the places the platform will
/// write (the message directory, a file name it will use) never redirect
/// the write or the ownership hand-over (root mode) to a host path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn planted_symlinks_do_not_redirect_attachment_writes() {
    let Some(s) = setup() else { return };
    s.sandbox.prepare_workspace(&s.agent).await.unwrap();
    let victim = s.outside.join("victim.txt");
    std::fs::write(&victim, "UNTOUCHED").unwrap();
    let before = std::fs::metadata(&victim).unwrap();

    let session = s
        .sandbox
        .start(&s.agent, RunId::new(), NetworkMode::None)
        .await
        .unwrap();
    let out = session
        .exec(
            ExecRequest::shell(format!(
                "set -e; mkdir -p /workspace/inbox/m3; \
                 ln -s {o} /workspace/inbox/m2; \
                 ln -s {v} /workspace/inbox/m3/notes.txt; \
                 ln -s {o} /workspace/inbox/m3/data.csv",
                o = sq(&s.outside),
                v = sq(&victim)
            )),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    assert_eq!(out.exit_code, Some(0), "{out:?}");
    session.stop().await.unwrap();

    let base = serve(
        HashMap::from([("/a", &b"PAYLOAD\n"[..])]),
        Duration::from_millis(10),
    )
    .await;
    let att = |name: &str| Attachment {
        filename: name.into(),
        url: format!("{base}/a"),
        size: 8,
    };
    let client = reqwest::Client::new();
    let ws = &s.agent.workspace_dir;
    let r2 = download_attachments(&client, ws, "m2", &[att("notes.txt")], 1024).await;
    assert!(r2.is_err(), "symlinked message dir accepted: {r2:?}");
    let r3 = download_attachments(
        &client,
        ws,
        "m3",
        &[att("notes.txt"), att("data.csv")],
        1024,
    )
    .await
    .unwrap();

    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "UNTOUCHED");
    let after = std::fs::metadata(&victim).unwrap();
    assert_eq!((after.uid(), after.gid()), (before.uid(), before.gid()));
    assert_eq!(listing(&s.outside), ["victim.txt"]);
    for f in &r3.saved {
        let p = ws.join(&f.relative_path);
        let m = std::fs::symlink_metadata(&p).unwrap();
        assert!(m.file_type().is_file(), "{}", p.display());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "PAYLOAD\n");
        if s.as_root {
            assert_eq!((m.uid(), m.gid()), ROOT_MODE_USER, "{}", p.display());
        }
    }
    // The planted links themselves are still links (not followed by a
    // chown in root mode).
    if s.as_root {
        let l = std::fs::symlink_metadata(ws.join("inbox/m3/notes.txt")).unwrap();
        assert!(l.file_type().is_symlink());
    }
}

/// Root mode: the egress resolver file the platform writes as root is
/// usable by the non-root container user (names resolve), and files the
/// agent creates are owned by that user on the host.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn root_mode_egress_dns_and_file_ownership() {
    let Some(s) = setup() else { return };
    if !s.as_root {
        eprintln!("SKIPPED: runs only as root");
        return;
    }
    let session = s
        .sandbox
        .start(&s.agent, RunId::new(), NetworkMode::Egress)
        .await
        .unwrap();
    let out = session
        .exec(
            ExecRequest::shell(
                "id -u; id -g; cat /etc/resolv.conf >/dev/null && echo resolv-readable; \
                 echo x > /workspace/made-inside; mkdir /workspace/d; echo y > /workspace/d/f",
            ),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert_eq!(out.exit_code, Some(0), "{out:?}");
    assert_eq!(stdout, "2001\n2001\nresolv-readable\n");
    let internet = std::net::TcpStream::connect_timeout(
        &"1.1.1.1:443".parse().unwrap(),
        Duration::from_secs(3),
    )
    .is_ok();
    if internet {
        let out = session
            .exec(
                ExecRequest::shell("getent hosts example.com"),
                Duration::from_secs(60),
            )
            .await
            .unwrap();
        assert_eq!(out.exit_code, Some(0), "{out:?}");
    }
    session.stop().await.unwrap();
    let ws = &s.agent.workspace_dir;
    for p in [ws.join("made-inside"), ws.join("d"), ws.join("d/f")] {
        let m = std::fs::symlink_metadata(&p).unwrap();
        assert_eq!((m.uid(), m.gid()), ROOT_MODE_USER, "{}", p.display());
    }
    eprintln!(
        "root mode (gv2) verified with runtime {}",
        agents_sandbox::test_runtime()
    );
}
