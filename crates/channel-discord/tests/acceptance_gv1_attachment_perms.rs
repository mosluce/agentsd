//! gvisor-sandbox wave 1, track B acceptance (independent tester, round 1),
//! task 3.2 / spec "每個 Agent 擁有獨立工作目錄": tenant directories and
//! workspaces on the host are only accessible to the platform's user.
//!
//! Attachments are written into the agent's workspace on the host. When the
//! workspace (or the tenant levels above it) does not exist yet, the levels
//! the download creates must be `0700` like everywhere else, not `0755`.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use agents_channel_discord::attachments::download_attachments;
use agents_core::channel::Attachment;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn serve_one_file(body: &'static [u8]) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    }
                }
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

struct TempRoot(PathBuf);

impl TempRoot {
    fn new() -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "agents-gv1-attach-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        Self(dir)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn mode(p: &Path) -> u32 {
    std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777
}

#[tokio::test]
async fn attachment_download_creates_missing_tenant_levels_private() {
    let root = TempRoot::new();
    let data = root.0.join("data");
    std::fs::create_dir(&data).unwrap();
    std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
    let ws = data.join("tenants/t1/agents/a1/workspace");
    let base = serve_one_file(b"hello").await;

    let res = download_attachments(
        &reqwest::Client::new(),
        &ws,
        "123",
        &[Attachment {
            filename: "a.txt".into(),
            url: format!("{base}/a"),
            size: 5,
        }],
        1024,
    )
    .await
    .unwrap();
    assert_eq!(res.saved.len(), 1);

    for p in ws.ancestors().take(5) {
        assert_eq!(
            mode(p),
            0o700,
            "{} was created accessible to other host users",
            p.display()
        );
    }
}
