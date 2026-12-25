//! Acceptance tests for task 8.5 ("附件傳遞") and the typing indicator of 8.4.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use agents_channel_discord::attachments::{
    AttachmentError, InboxResult, append_attachment_note, download_attachments, sanitize_filename,
};
use agents_channel_discord::{TYPING_INTERVAL, start_typing};
use agents_core::channel::{Attachment, ConversationRef};
use agents_core::testing::FakeChannel;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// How the test server answers a path.
#[derive(Clone)]
enum Body {
    /// 200 with Content-Length.
    Sized(Vec<u8>),
    /// 200 without Content-Length (body delimited by connection close).
    Unsized(Vec<u8>),
}

async fn serve(files: HashMap<&'static str, Body>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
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
                let req = String::from_utf8_lossy(&buf).to_string();
                let path = req.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let resp = match files.get(path.as_str()) {
                    Some(Body::Sized(b)) => {
                        let mut r = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            b.len()
                        )
                        .into_bytes();
                        r.extend_from_slice(b);
                        r
                    }
                    Some(Body::Unsized(b)) => {
                        let mut r = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
                        r.extend_from_slice(b);
                        r
                    }
                    None => {
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_vec()
                    }
                };
                let _ = sock.write_all(&resp).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    format!("http://{addr}")
}

fn temp_root(tag: &str) -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "agents-discord-acceptance-{tag}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn att(base: &str, path: &str, name: &str, size: u64) -> Attachment {
    Attachment {
        filename: name.into(),
        url: format!("{base}{path}"),
        size,
    }
}

/// All regular files under `root`, as paths relative to it.
fn files_under(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for e in std::fs::read_dir(&dir).unwrap() {
            let e = e.unwrap();
            let ty = e.file_type().unwrap();
            if ty.is_dir() {
                stack.push(e.path());
            } else {
                out.push(e.path().strip_prefix(root).unwrap().to_path_buf());
            }
        }
    }
    out.sort();
    out
}

const CLIENT_MAX: u64 = 1024 * 1024;

#[tokio::test]
async fn files_land_in_the_right_agent_workspace_only() {
    let base = serve(HashMap::from([
        ("/a", Body::Sized(b"alpha data".to_vec())),
        ("/b", Body::Sized(b"beta data".to_vec())),
    ]))
    .await;
    let root = temp_root("iso");
    let ws_alpha = root.join("alpha");
    let ws_beta = root.join("beta");
    std::fs::create_dir_all(&ws_beta).unwrap();
    let client = reqwest::Client::new();

    let res = download_attachments(
        &client,
        &ws_alpha,
        "111",
        &[att(&base, "/a", "notes.txt", 10)],
        CLIENT_MAX,
    )
    .await
    .unwrap();
    assert!(res.skipped.is_empty(), "{:?}", res.skipped);
    assert_eq!(res.saved.len(), 1);
    let saved = &res.saved[0];
    assert_eq!(saved.original_name, "notes.txt");
    assert_eq!(saved.relative_path, Path::new("inbox/111/notes.txt"));
    assert!(saved.relative_path.is_relative());
    assert_eq!(saved.container_path(), "/workspace/inbox/111/notes.txt");
    assert_eq!(
        std::fs::read(ws_alpha.join(&saved.relative_path)).unwrap(),
        b"alpha data"
    );

    download_attachments(
        &client,
        &ws_beta,
        "222",
        &[att(&base, "/b", "notes.txt", 9)],
        CLIENT_MAX,
    )
    .await
    .unwrap();

    assert_eq!(
        files_under(&ws_alpha),
        vec![PathBuf::from("inbox/111/notes.txt")]
    );
    assert_eq!(
        files_under(&ws_beta),
        vec![PathBuf::from("inbox/222/notes.txt")]
    );
    assert_eq!(
        std::fs::read(ws_beta.join("inbox/222/notes.txt")).unwrap(),
        b"beta data"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn hostile_file_names_cannot_escape_the_message_dir() {
    let base = serve(HashMap::from([("/f", Body::Sized(b"x".to_vec()))])).await;
    let root = temp_root("trav");
    let ws = root.join("ws");
    let names = [
        "../../escape.txt",
        "..\\..\\escape2.txt",
        "/etc/passwd",
        "..",
        ".",
        "",
        ".bashrc",
        "a/../../b.txt",
        "nul\0byte.txt",
        "C:\\Windows\\evil.dll",
        "報告.pdf",
    ];
    let atts: Vec<_> = names.iter().map(|n| att(&base, "/f", n, 1)).collect();
    let res = download_attachments(&reqwest::Client::new(), &ws, "333", &atts, CLIENT_MAX)
        .await
        .unwrap();
    assert!(res.skipped.is_empty(), "{:?}", res.skipped);
    assert_eq!(res.saved.len(), names.len());

    let msg_dir = ws.join("inbox/333");
    for s in &res.saved {
        let comps: Vec<_> = s.relative_path.components().collect();
        assert_eq!(comps.len(), 3, "{:?}", s.relative_path);
        assert!(
            comps.iter().all(|c| matches!(c, Component::Normal(_))),
            "{:?}",
            s.relative_path
        );
        let file = s.relative_path.file_name().unwrap().to_string_lossy();
        assert!(!file.starts_with('.'), "hidden / dot name {file}");
        assert!(ws.join(&s.relative_path).starts_with(&msg_dir));
        assert!(ws.join(&s.relative_path).is_file());
        let cp = s.container_path();
        assert!(cp.starts_with("/workspace/inbox/333/"), "{cp}");
        assert!(!cp.contains(".."), "{cp}");
    }
    // Nothing was written outside the message directory.
    assert!(
        files_under(&root)
            .iter()
            .all(|p| p.starts_with("ws/inbox/333")),
        "{:?}",
        files_under(&root)
    );
    // Same names keep distinct files (no overwrite).
    let unique: std::collections::HashSet<_> =
        res.saved.iter().map(|s| s.relative_path.clone()).collect();
    assert_eq!(unique.len(), names.len());
    assert!(
        res.saved
            .iter()
            .any(|s| s.relative_path.ends_with("報告.pdf"))
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn sanitize_filename_returns_one_safe_component() {
    for name in ["../x", "..", "a/b\\c", "/", "\n\r\t", "...", "con:tent?*"] {
        let s = sanitize_filename(name);
        assert!(!s.is_empty());
        assert!(!s.contains('/') && !s.contains('\\'), "{s}");
        assert!(!s.starts_with('.'), "{s}");
        assert!(s.chars().all(|c| !c.is_control()), "{s:?}");
    }
    let long = "a".repeat(1000) + ".txt";
    assert!(sanitize_filename(&long).chars().count() <= 255);
}

#[tokio::test]
async fn size_cap_applies_to_declared_and_actual_size() {
    let big = vec![b'z'; 4096];
    let base = serve(HashMap::from([
        ("/declared", Body::Sized(b"small".to_vec())),
        ("/lying", Body::Sized(big.clone())),
        ("/stream", Body::Unsized(big)),
        ("/ok", Body::Sized(b"fine".to_vec())),
    ]))
    .await;
    let root = temp_root("cap");
    let ws = root.join("ws");
    let res = download_attachments(
        &reqwest::Client::new(),
        &ws,
        "444",
        &[
            att(&base, "/declared", "declared.bin", 10_000),
            att(&base, "/lying", "lying.bin", 10),
            att(&base, "/stream", "stream.bin", 10),
            att(&base, "/missing", "missing.bin", 10),
            att(&base, "/ok", "ok.txt", 4),
        ],
        1024,
    )
    .await
    .unwrap();
    let saved: Vec<_> = res.saved.iter().map(|s| s.original_name.as_str()).collect();
    assert_eq!(saved, vec!["ok.txt"]);
    let mut skipped: Vec<_> = res
        .skipped
        .iter()
        .map(|s| s.original_name.as_str())
        .collect();
    skipped.sort();
    assert_eq!(
        skipped,
        vec!["declared.bin", "lying.bin", "missing.bin", "stream.bin"]
    );
    // No partial oversized files are left behind.
    assert_eq!(files_under(&ws), vec![PathBuf::from("inbox/444/ok.txt")]);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn message_id_cannot_be_used_for_traversal() {
    let root = temp_root("mid");
    let ws = root.join("ws");
    let a = Attachment {
        filename: "x.txt".into(),
        url: "http://127.0.0.1:9/x".into(),
        size: 1,
    };
    for bad in ["../evil", "..", "", "a/b", "/abs", "1\\2"] {
        let err = download_attachments(
            &reqwest::Client::new(),
            &ws,
            bad,
            std::slice::from_ref(&a),
            10,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, AttachmentError::InvalidMessageId(_)),
            "{bad:?}: {err}"
        );
    }
    assert!(!root.join("evil").exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[tokio::test]
async fn symlinked_inbox_is_refused() {
    let base = serve(HashMap::from([("/f", Body::Sized(b"x".to_vec()))])).await;
    let root = temp_root("link");
    let ws = root.join("ws");
    let outside = root.join("outside");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, ws.join("inbox")).unwrap();
    let res = download_attachments(
        &reqwest::Client::new(),
        &ws,
        "555",
        &[att(&base, "/f", "f.txt", 1)],
        10,
    )
    .await;
    assert!(res.is_err() || res.unwrap().saved.is_empty());
    assert!(files_under(&outside).is_empty(), "wrote through symlink");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn repeated_download_does_not_overwrite_existing_file() {
    let base = serve(HashMap::from([
        ("/v1", Body::Sized(b"v1".to_vec())),
        ("/v2", Body::Sized(b"v2".to_vec())),
    ]))
    .await;
    let root = temp_root("dup");
    let ws = root.join("ws");
    let client = reqwest::Client::new();
    let first = download_attachments(&client, &ws, "666", &[att(&base, "/v1", "same.txt", 2)], 10)
        .await
        .unwrap();
    let second = download_attachments(&client, &ws, "666", &[att(&base, "/v2", "same.txt", 2)], 10)
        .await
        .unwrap();
    let p1 = ws.join(&first.saved[0].relative_path);
    let p2 = ws.join(&second.saved[0].relative_path);
    assert_ne!(p1, p2);
    assert_eq!(std::fs::read(p1).unwrap(), b"v1");
    assert_eq!(std::fs::read(p2).unwrap(), b"v2");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn prompt_note_lists_container_paths() {
    let base = serve(HashMap::from([
        ("/a", Body::Sized(b"1".to_vec())),
        ("/b", Body::Sized(b"2".to_vec())),
    ]))
    .await;
    let root = temp_root("note");
    let ws = root.join("ws");
    let res = download_attachments(
        &reqwest::Client::new(),
        &ws,
        "777",
        &[
            att(&base, "/a", "data.csv", 1),
            att(&base, "/b", "../img.png", 1),
        ],
        10,
    )
    .await
    .unwrap();
    let prompt = append_attachment_note("What is in these files?", &res);
    assert!(prompt.starts_with("What is in these files?"));
    assert!(prompt.contains("/workspace/inbox/777/data.csv"), "{prompt}");
    assert!(prompt.contains("/workspace/inbox/777/img.png"), "{prompt}");
    assert!(!prompt.contains(".."), "{prompt}");
    // No host paths leak into the prompt.
    assert!(!prompt.contains(&*ws.to_string_lossy()), "{prompt}");
    assert_eq!(
        append_attachment_note("plain", &InboxResult::default()),
        "plain"
    );
    let _ = std::fs::remove_dir_all(&root);
}

// ---- typing indicator ----

fn conversation() -> ConversationRef {
    ConversationRef {
        channel_kind: "fake".into(),
        channel_key: "c1".into(),
        conversation_key: "t1".into(),
    }
}

#[test]
fn typing_refresh_is_below_discord_typing_timeout() {
    // Discord's typing indicator lasts ~10s; the task asks for ~8s.
    assert!(TYPING_INTERVAL <= Duration::from_secs(9));
    assert!(TYPING_INTERVAL >= Duration::from_secs(5));
}

#[tokio::test]
async fn typing_starts_immediately_refreshes_and_stops_on_drop() {
    let channel = Arc::new(FakeChannel::default());
    let guard = start_typing(channel.clone(), conversation());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(channel.working.lock().unwrap().len(), 1, "immediate typing");

    tokio::time::sleep(TYPING_INTERVAL).await;
    assert_eq!(channel.working.lock().unwrap().len(), 2, "refreshed");

    drop(guard);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let n = channel.working.lock().unwrap().len();
    tokio::time::sleep(TYPING_INTERVAL + Duration::from_millis(300)).await;
    assert_eq!(channel.working.lock().unwrap().len(), n, "stopped");
    assert!(
        channel
            .working
            .lock()
            .unwrap()
            .iter()
            .all(|c| *c == conversation())
    );
}
