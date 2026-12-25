//! gvisor-sandbox design D3, root mode: when the platform runs as root,
//! tool containers run as the configured non-root `[sandbox]
//! container_user`, the workspace is handed to that identity, and files the
//! platform writes into the workspace before a run (message attachments in
//! `inbox/`) end up owned by it too, so the agent can create, modify and
//! delete files everywhere in `/workspace`, including its inbox.
//!
//! Runs only as root (skipped otherwise) with a reachable Docker engine.
//! Build the test as a normal user and run the binary under sudo, e.g. in
//! the Lima VM (keeps the target directory owned by the user):
//!
//! ```sh
//! cargo test -p agentsd --test root_mode_docker --no-run   # prints the binary
//! sudo AGENTS_TEST_RUNTIME=runsc <binary> --nocapture
//! ```

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::time::Duration;

use agents_channel_discord::attachments::download_attachments;
use agents_core::channel::Attachment;
use agents_core::sandbox::{ExecRequest, NetworkMode, ToolSandbox};
use agents_core::testing::agent_spec;
use agents_core::{RunId, host_fs};
use agents_sandbox::{DockerToolSandbox, LABEL_INSTANCE, SandboxConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const TOOL_IMAGE: &str = "agents-tools:dev";
/// Not the uid of any user in the image or the dev VM.
const CONTAINER_USER: (u32, u32) = (2001, 2001);

/// Serves fixed bodies over plain HTTP (path -> body).
async fn serve(files: HashMap<&'static str, &'static [u8]>) -> String {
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
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn root_platform_hands_workspace_and_inbox_to_the_container_user() {
    let root = tempfile::tempdir().unwrap();
    let me = host_fs::process_identity(root.path()).unwrap();
    if !me.is_root() {
        eprintln!("SKIPPED: runs only as root (see the module docs)");
        return;
    }
    let docker_ok = std::process::Command::new("docker")
        .args(["image", "inspect", TOOL_IMAGE])
        .output()
        .is_ok_and(|o| o.status.success());
    if !docker_ok {
        eprintln!("SKIPPED: Docker or {TOOL_IMAGE} not available");
        return;
    }

    let instance = format!(
        "rootmode{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let _cleanup = Cleanup(instance.clone());
    let data_dir = root.path().join("data");
    let mut config = SandboxConfig::new(TOOL_IMAGE, &data_dir);
    config.runtime = agents_sandbox::test_runtime();
    config.instance = instance;
    config.user = format!("{}:{}", CONTAINER_USER.0, CONTAINER_USER.1);
    let sandbox = DockerToolSandbox::connect(config).unwrap();
    let user = sandbox.container_user().await.unwrap();
    assert!(user.chown_workspace);
    assert_eq!(user.user_spec(), "2001:2001");

    let mut agent = agent_spec("rootmode");
    agent.workspace_dir = data_dir
        .join("tenants")
        .join(agent.tenant_id.to_string())
        .join("agents")
        .join(agent.key.to_string())
        .join("workspace");

    // A message with attachments arrives before the agent ever ran: the
    // chat path prepares the workspace, then saves the attachments.
    sandbox.prepare_workspace(&agent).await.unwrap();
    let base = serve(HashMap::from([
        ("/a", &b"from discord\n"[..]),
        ("/b", &b"second\n"[..]),
    ]))
    .await;
    let attachments = [
        Attachment {
            filename: "notes.txt".into(),
            url: format!("{base}/a"),
            size: 13,
        },
        Attachment {
            filename: "data.csv".into(),
            url: format!("{base}/b"),
            size: 7,
        },
    ];
    let saved = download_attachments(
        &reqwest::Client::new(),
        &agent.workspace_dir,
        "4242",
        &attachments,
        1024,
    )
    .await
    .unwrap();
    assert_eq!(saved.saved.len(), 2, "{saved:?}");

    // Everything the platform wrote belongs to the container user.
    let ws = &agent.workspace_dir;
    for p in [
        ws.clone(),
        ws.join("inbox"),
        ws.join("inbox/4242"),
        ws.join("inbox/4242/notes.txt"),
        ws.join("inbox/4242/data.csv"),
    ] {
        let m = std::fs::symlink_metadata(&p).unwrap();
        assert_eq!((m.uid(), m.gid()), CONTAINER_USER, "{}", p.display());
    }

    let session = sandbox
        .start(&agent, RunId::new(), NetworkMode::None)
        .await
        .unwrap();
    let out = session
        .exec(
            ExecRequest::shell(
                "set -e; id -u; id -g; \
                 echo new > /workspace/new.txt; echo more >> /workspace/new.txt; \
                 mkdir -p /workspace/dir/sub; echo x > /workspace/dir/sub/f; rm -r /workspace/dir; \
                 echo edited >> /workspace/inbox/4242/notes.txt; \
                 rm /workspace/inbox/4242/data.csv; \
                 echo reply > /workspace/inbox/4242/reply.txt; \
                 mv /workspace/inbox/4242/reply.txt /workspace/inbox/reply.txt; \
                 cat /workspace/inbox/4242/notes.txt; ls /workspace/inbox/4242",
            ),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.exit_code,
        Some(0),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stdout, "2001\n2001\nfrom discord\nedited\nnotes.txt\n");
    session.stop().await.unwrap();

    // The changes are on the host, owned by the container user, and the
    // workspace stayed private.
    assert_eq!(
        std::fs::read_to_string(ws.join("new.txt")).unwrap(),
        "new\nmore\n"
    );
    assert!(!ws.join("inbox/4242/data.csv").exists());
    assert!(!ws.join("dir").exists());
    let m = std::fs::metadata(ws.join("inbox/reply.txt")).unwrap();
    assert_eq!((m.uid(), m.gid()), CONTAINER_USER);
    let mode = std::fs::metadata(ws).unwrap().mode() & 0o777;
    assert_eq!(mode, 0o700);
    eprintln!(
        "root mode verified with runtime {}",
        agents_sandbox::test_runtime()
    );
}
