//! Downloading message attachments into the agent workspace.
//!
//! Files land in `<workspace>/inbox/<message_id>/<file>`, which the agent
//! sees as `/workspace/inbox/<message_id>/<file>` inside its container.

use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use agents_core::channel::{Attachment, AttachmentAccess, AttachmentRequest};
use tokio::io::AsyncWriteExt;

pub const INBOX_DIR: &str = "inbox";
/// Mount point of the agent workspace inside the container.
pub const CONTAINER_WORKSPACE: &str = "/workspace";
/// Default per-file size cap (Discord's own upload limit for most servers).
pub const DEFAULT_MAX_BYTES: u64 = 25 * 1024 * 1024;
const MAX_FILENAME_CHARS: usize = 100;
const MAX_NAME_ATTEMPTS: usize = 100;

#[derive(Debug, thiserror::Error)]
pub enum AttachmentError {
    #[error("invalid message id {0:?}")]
    InvalidMessageId(String),
    #[error("unsafe inbox path {0}: not a plain directory")]
    UnsafePath(PathBuf),
    #[error("cannot prepare inbox directory: {0}")]
    Io(#[from] io::Error),
}

/// Saved files up to this size are also handed back in memory
/// ([`SavedAttachment::data`]) so they can be checked for images without
/// opening the agent-writable file again (agent-image-input D1).
pub const KEEP_BYTES_MAX: u64 = 20 * 1024 * 1024;

#[derive(Clone, PartialEq, Eq)]
pub struct SavedAttachment {
    pub original_name: String,
    /// Path relative to the workspace, e.g. `inbox/123/report.pdf`.
    pub relative_path: PathBuf,
    /// The bytes written to the file, when it is at most
    /// [`KEEP_BYTES_MAX`] bytes; `None` for larger files. `Debug` shows
    /// only the length.
    pub data: Option<Vec<u8>>,
}

impl std::fmt::Debug for SavedAttachment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SavedAttachment")
            .field("original_name", &self.original_name)
            .field("relative_path", &self.relative_path)
            .field("data", &self.data.as_ref().map(Vec::len))
            .finish()
    }
}

impl SavedAttachment {
    /// Path as seen inside the container.
    pub fn container_path(&self) -> String {
        let rel: Vec<_> = self
            .relative_path
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect();
        format!("{CONTAINER_WORKSPACE}/{}", rel.join("/"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedAttachment {
    pub original_name: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InboxResult {
    pub saved: Vec<SavedAttachment>,
    pub skipped: Vec<SkippedAttachment>,
}

/// Download `attachments` of message `message_id` into
/// `<workspace>/inbox/<message_id>/`.
///
/// Per-file failures (HTTP errors, files over `max_bytes`) are reported in
/// [`InboxResult::skipped`]; only problems with the inbox directory itself
/// are errors. File names are sanitized and never escape the directory; an
/// existing file is never overwritten.
pub async fn download_attachments(
    client: &reqwest::Client,
    workspace: &Path,
    message_id: &str,
    attachments: &[Attachment],
    max_bytes: u64,
) -> Result<InboxResult, AttachmentError> {
    download_attachments_with(client, workspace, message_id, attachments, max_bytes, &[]).await
}

/// [`download_attachments`] with download access for URLs that need more
/// than a plain GET (e.g. LINE's `line-content:<message id>`, which maps to
/// LINE's content endpoint with a bearer token). Each attachment's URL is
/// offered to `access` in order; the first that recognizes it decides the
/// real URL and the request headers. Other URLs are fetched with a plain
/// GET, exactly as [`download_attachments`] does. The headers may carry
/// credentials: they only go to the resolved URL, are never logged and
/// never appear in a skip reason (the agent sees those).
pub async fn download_attachments_with(
    client: &reqwest::Client,
    workspace: &Path,
    message_id: &str,
    attachments: &[Attachment],
    max_bytes: u64,
    access: &[Arc<dyn AttachmentAccess>],
) -> Result<InboxResult, AttachmentError> {
    download_into(
        client,
        workspace,
        message_id,
        attachments,
        max_bytes,
        access,
        KEEP_BYTES_MAX,
    )
    .await
}

/// [`download_attachments_with`] with the in-memory cap `keep_max` (tests
/// use a small one).
async fn download_into(
    client: &reqwest::Client,
    workspace: &Path,
    message_id: &str,
    attachments: &[Attachment],
    max_bytes: u64,
    access: &[Arc<dyn AttachmentAccess>],
    keep_max: u64,
) -> Result<InboxResult, AttachmentError> {
    let mut result = InboxResult::default();
    if attachments.is_empty() {
        return Ok(result);
    }
    if message_id.is_empty()
        || !message_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(AttachmentError::InvalidMessageId(message_id.to_owned()));
    }

    // The workspace is writable by the agent, and a sandbox of the same
    // agent may be running right now (another conversation, a scheduled
    // run). Every directory below the workspace is opened once and checked
    // to be a real directory; files are then created relative to that
    // handle, so swapping a directory for a symlink while a download is in
    // flight cannot redirect the write to a host path. See [`DirHandle`].
    // Missing tenant / agent / workspace levels are created private (0700),
    // matching how the platform creates them elsewhere.
    let (ws, id) = (workspace.to_owned(), message_id.to_owned());
    let (dir, owner) = tokio::task::spawn_blocking(move || {
        agents_core::host_fs::create_private_dir_all(&ws)?;
        let root = DirHandle::open(&ws)?;
        // A platform running as root hands the workspace to the non-root
        // container user; what is written into it must belong to that user
        // too, or the agent could not modify or delete its own inbox.
        let owner = WorkspaceOwner::of(&root.file)?;
        let inbox = root.subdir(INBOX_DIR)?;
        owner.adopt(&inbox.file, &inbox.path);
        let dir = inbox.subdir(&id)?;
        owner.adopt(&dir.file, &dir.path);
        Ok::<_, AttachmentError>((Arc::new(dir), owner))
    })
    .await
    .map_err(io::Error::other)??;

    for a in attachments {
        let skip = |reason: String| SkippedAttachment {
            original_name: a.filename.clone(),
            reason,
        };
        if a.size > max_bytes {
            result.skipped.push(skip(too_large(max_bytes)));
            continue;
        }
        let request = resolve_request(access, &a.url);
        match download_one(client, &dir, owner, a, &request, max_bytes, keep_max).await {
            Ok((name, data)) => {
                result.saved.push(SavedAttachment {
                    original_name: a.filename.clone(),
                    relative_path: Path::new(INBOX_DIR).join(message_id).join(name),
                    data,
                });
            }
            Err(reason) => {
                tracing::warn!(file = %a.filename, %reason, "attachment not downloaded");
                result.skipped.push(skip(reason));
            }
        }
    }
    Ok(result)
}

/// Append a note listing the attachment paths (as seen by the agent) to the
/// prompt. Returns the prompt unchanged when there were no attachments.
pub fn append_attachment_note(prompt: &str, inbox: &InboxResult) -> String {
    if inbox.saved.is_empty() && inbox.skipped.is_empty() {
        return prompt.to_owned();
    }
    let mut out = prompt.trim_end().to_owned();
    if !inbox.saved.is_empty() {
        out.push_str("\n\n[The user attached these files:]");
        for s in &inbox.saved {
            out.push_str(&format!("\n- {}", s.container_path()));
        }
    }
    if !inbox.skipped.is_empty() {
        out.push_str("\n\n[These attachments could not be downloaded:]");
        for s in &inbox.skipped {
            out.push_str(&format!(
                "\n- {} ({})",
                sanitize_filename(&s.original_name),
                s.reason
            ));
        }
    }
    out
}

/// A safe, single-component file name: no separators, no leading dots, no
/// control characters, bounded length.
pub fn sanitize_filename(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ' | '(' | ')') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let cleaned = cleaned.trim().trim_start_matches('.');
    let mut out: String = cleaned.chars().take(MAX_FILENAME_CHARS).collect();
    out = out.trim_end_matches(['.', ' ']).to_owned();
    if out.is_empty() {
        out = "file".to_owned();
    }
    out
}

fn too_large(max_bytes: u64) -> String {
    format!("larger than {max_bytes} bytes")
}

/// The owner of the agent workspace, whose files the platform writes into it.
#[derive(Debug, Clone, Copy)]
struct WorkspaceOwner {
    uid: u32,
    gid: u32,
}

impl WorkspaceOwner {
    fn of(workspace: &File) -> io::Result<Self> {
        let meta = workspace.metadata()?;
        Ok(Self {
            uid: meta.uid(),
            gid: meta.gid(),
        })
    }

    /// Give the open file or directory to the workspace owner if it belongs
    /// to someone else. This only happens when the platform runs as root.
    /// Works on the handle (`fchown`), so a path swapped meanwhile can never
    /// redirect it; a failure is logged, the file stays readable.
    fn adopt(&self, file: &File, path: &Path) {
        let Ok(meta) = file.metadata() else {
            return;
        };
        if meta.uid() == self.uid && meta.gid() == self.gid {
            return;
        }
        if let Err(e) = std::os::unix::fs::fchown(file, Some(self.uid), Some(self.gid)) {
            tracing::warn!(path = %path.display(), error = %e, "cannot hand attachment to the workspace owner");
        }
    }
}

/// `(path, dev, ino)` of a directory as it was opened.
type Identity = (PathBuf, u64, u64);

/// An open directory inside (or at) the agent workspace.
///
/// The agent can rename, delete or replace anything below its workspace at
/// any moment, so a path like `inbox/<message>/file` must not be resolved
/// again after it was checked. A directory is opened once (`lstat`, `open`,
/// then the open file must be the same inode as the `lstat` saw, so a
/// symlink is never followed) and entries are reached relative to the open
/// directory:
///
/// - on Linux through `/proc/self/fd/<fd>/<name>`, which the kernel resolves
///   from the open file, not from the original path (the `openat` family
///   without `unsafe` or extra crates). If the agent deletes the directory,
///   creating an entry in it fails; if it puts a symlink in its place, the
///   symlink is never used.
/// - elsewhere (macOS, development only) by path, after re-checking that
///   every directory from the workspace down is still the inode that was
///   opened, and checking again after a file was created and before
///   anything is written into it. This leaves a tiny window between the
///   check and the `open` in which a file could be created empty elsewhere.
struct DirHandle {
    file: File,
    /// The path the directory was opened at (for messages, and the path
    /// based fallback).
    path: PathBuf,
    /// This directory and every directory it was opened through.
    chain: Vec<Identity>,
}

/// Whether entries can be reached through `/proc/self/fd`.
fn fd_paths() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        let ok = cfg!(target_os = "linux") && Path::new("/proc/self/fd").is_dir();
        if cfg!(target_os = "linux") && !ok {
            tracing::warn!(
                "/proc/self/fd is not available; attachment writes fall back to path checks"
            );
        }
        ok
    })
}

impl DirHandle {
    /// Open `path`, which must be a real directory (not a symlink).
    fn open(path: &Path) -> Result<Self, AttachmentError> {
        Self::open_at(path, path.to_owned(), Vec::new())
    }

    /// Open the directory found at `resolve` (logically `path`).
    fn open_at(
        resolve: &Path,
        path: PathBuf,
        mut chain: Vec<Identity>,
    ) -> Result<Self, AttachmentError> {
        let unsafe_path = || AttachmentError::UnsafePath(path.clone());
        let before = std::fs::symlink_metadata(resolve)?;
        if !before.file_type().is_dir() {
            return Err(unsafe_path());
        }
        let file = File::open(resolve)?;
        let meta = file.metadata()?;
        if !meta.is_dir() || meta.dev() != before.dev() || meta.ino() != before.ino() {
            // Replaced between the check and the open.
            return Err(unsafe_path());
        }
        chain.push((path.clone(), meta.dev(), meta.ino()));
        Ok(Self { file, path, chain })
    }

    /// Where the entry `name` of this directory is reached.
    fn entry(&self, name: &str) -> PathBuf {
        if fd_paths() {
            use std::os::fd::AsRawFd;
            PathBuf::from(format!("/proc/self/fd/{}/{name}", self.file.as_raw_fd()))
        } else {
            self.path.join(name)
        }
    }

    /// Path based fallback only: every directory from the workspace down is
    /// still the one that was opened.
    fn verify(&self) -> io::Result<()> {
        if fd_paths() {
            return Ok(());
        }
        for (path, dev, ino) in &self.chain {
            let m = std::fs::symlink_metadata(path)?;
            if !m.file_type().is_dir() || m.dev() != *dev || m.ino() != *ino {
                return Err(io::Error::other(format!(
                    "{} was replaced while saving",
                    path.display()
                )));
            }
        }
        Ok(())
    }

    /// Open (creating it if missing) the subdirectory `name`, refusing
    /// anything but a real directory.
    fn subdir(&self, name: &str) -> Result<Self, AttachmentError> {
        self.verify()?;
        let at = self.entry(name);
        match std::fs::create_dir(&at) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        let dir = Self::open_at(&at, self.path.join(name), self.chain.clone())?;
        dir.verify()?;
        Ok(dir)
    }

    /// Create a new file in this directory (never following or replacing
    /// an existing entry), adding a numeric suffix on name clashes.
    fn create_unique(&self, name: &str) -> io::Result<(File, String)> {
        let (stem, ext) = match name.rsplit_once('.') {
            Some((s, e)) if !s.is_empty() => (s, format!(".{e}")),
            _ => (name, String::new()),
        };
        for i in 0..MAX_NAME_ATTEMPTS {
            let candidate = if i == 0 {
                name.to_owned()
            } else {
                format!("{stem}-{i}{ext}")
            };
            self.verify()?;
            let at = self.entry(&candidate);
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&at)
            {
                Ok(f) => {
                    self.verify_created(&at, &f)?;
                    return Ok((f, candidate));
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "too many files with the same name",
        ))
    }

    /// Path based fallback only: the new file is where it was meant to be,
    /// before anything is written into it.
    fn verify_created(&self, at: &Path, file: &File) -> io::Result<()> {
        if fd_paths() {
            return Ok(());
        }
        let created = file.metadata()?;
        let placed = self.verify().and_then(|()| std::fs::symlink_metadata(at));
        match placed {
            Ok(m) if m.dev() == created.dev() && m.ino() == created.ino() => Ok(()),
            _ => {
                tracing::warn!(dir = %self.path.display(), "inbox directory replaced while creating an attachment");
                Err(io::Error::other(
                    "inbox directory was replaced while saving",
                ))
            }
        }
    }

    /// Remove the entry `name` (a partial download) from this directory.
    fn remove(&self, name: &str) {
        if self.verify().is_ok() {
            let _ = std::fs::remove_file(self.entry(name));
        }
    }
}

/// The request for `url`: decided by the first access that recognizes it,
/// else a plain GET of `url` itself.
fn resolve_request(access: &[Arc<dyn AttachmentAccess>], url: &str) -> AttachmentRequest {
    access
        .iter()
        .find_map(|a| a.resolve(url))
        .unwrap_or_else(|| AttachmentRequest {
            url: url.to_owned(),
            headers: Vec::new(),
        })
}

/// Returns the stored file name and, when the file is at most `keep_max`
/// bytes, the bytes written to it; or a user-facing reason on failure.
async fn download_one(
    client: &reqwest::Client,
    dir: &Arc<DirHandle>,
    owner: WorkspaceOwner,
    a: &Attachment,
    request: &AttachmentRequest,
    max_bytes: u64,
    keep_max: u64,
) -> Result<(String, Option<Vec<u8>>), String> {
    let mut builder = client.get(&request.url);
    for (name, value) in &request.headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    let mut resp = builder
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| format!("download failed: {}", e.without_url()))?;
    if resp.content_length().is_some_and(|len| len > max_bytes) {
        return Err(too_large(max_bytes));
    }

    let (target, wanted) = (Arc::clone(dir), sanitize_filename(&a.filename));
    let (file, name) = tokio::task::spawn_blocking(move || {
        let (file, name) = target.create_unique(&wanted)?;
        owner.adopt(&file, &target.path.join(&name));
        Ok::<_, io::Error>((file, name))
    })
    .await
    .map_err(io::Error::other)
    .and_then(|r| r)
    .map_err(|e| format!("cannot create file: {e}"))?;
    let mut file = tokio::fs::File::from_std(file);
    // The bytes are collected while they are written, so the caller never
    // has to open the agent-writable file again. Collecting stops (the
    // buffer is dropped) once the file grows past `keep_max`.
    let mut kept: Option<Vec<u8>> = Some(Vec::new());
    let written: Result<(), String> = async {
        let mut total = 0u64;
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("download failed: {}", e.without_url()))?
        {
            total += chunk.len() as u64;
            if total > max_bytes {
                return Err(too_large(max_bytes));
            }
            if total > keep_max {
                kept = None;
            } else if let Some(buf) = kept.as_mut() {
                buf.extend_from_slice(&chunk);
            }
            file.write_all(&chunk)
                .await
                .map_err(|e| format!("cannot write file: {e}"))?;
        }
        file.flush()
            .await
            .map_err(|e| format!("cannot write file: {e}"))
    }
    .await;
    if let Err(reason) = written {
        drop(file);
        let (target, partial) = (Arc::clone(dir), name);
        let _ = tokio::task::spawn_blocking(move || target.remove(&partial)).await;
        return Err(reason);
    }
    Ok((name, kept))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, Ordering};

    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    use super::*;

    /// Serves `files` (path → body) over plain HTTP; unknown paths are 404.
    async fn serve(files: HashMap<&'static str, Vec<u8>>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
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
                    let resp = match files.get(path.as_str()) {
                        Some(body) => {
                            let mut r = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            )
                            .into_bytes();
                            r.extend_from_slice(body);
                            r
                        }
                        None => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_vec(),
                    };
                    let _ = sock.write_all(&resp).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        format!("http://{addr}")
    }

    fn temp_root() -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "agents-discord-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn attachment(base: &str, path: &str, filename: &str, size: u64) -> Attachment {
        Attachment {
            filename: filename.into(),
            url: format!("{base}{path}"),
            size,
        }
    }

    #[test]
    fn filenames_are_sanitized() {
        assert_eq!(sanitize_filename("report.pdf"), "report.pdf");
        assert_eq!(sanitize_filename("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_filename("..\\..\\win.ini"), "win.ini");
        assert_eq!(sanitize_filename(".."), "file");
        assert_eq!(sanitize_filename(".bashrc"), "bashrc");
        assert_eq!(sanitize_filename("a\0b\nc.txt"), "a_b_c.txt");
        assert_eq!(sanitize_filename("報告 (1).docx"), "報告 (1).docx");
        assert_eq!(sanitize_filename(""), "file");
        assert_eq!(sanitize_filename(&"x".repeat(500)).chars().count(), 100);
    }

    #[tokio::test]
    async fn downloads_into_the_agent_inbox() {
        let base = serve(HashMap::from([
            ("/a.txt", b"hello".to_vec()),
            ("/evil", b"pwned".to_vec()),
        ]))
        .await;
        let root = temp_root();
        let ws_a = root.join("agents/agent-a/workspace");
        let ws_b = root.join("agents/agent-b/workspace");
        std::fs::create_dir_all(&ws_b).unwrap();

        let attachments = [
            attachment(&base, "/a.txt", "notes.txt", 5),
            attachment(&base, "/evil", "../../../agent-b/workspace/x.txt", 5),
            attachment(&base, "/a.txt", "notes.txt", 5),
        ];
        let client = reqwest::Client::new();
        let res = download_attachments(&client, &ws_a, "123", &attachments, 1024)
            .await
            .unwrap();
        assert!(res.skipped.is_empty(), "{:?}", res.skipped);
        let rels: Vec<_> = res.saved.iter().map(|s| s.relative_path.clone()).collect();
        assert_eq!(
            rels,
            vec![
                PathBuf::from("inbox/123/notes.txt"),
                PathBuf::from("inbox/123/x.txt"),
                PathBuf::from("inbox/123/notes-1.txt"),
            ]
        );
        assert_eq!(
            std::fs::read_to_string(ws_a.join("inbox/123/notes.txt")).unwrap(),
            "hello"
        );
        assert_eq!(
            std::fs::read_to_string(ws_a.join("inbox/123/x.txt")).unwrap(),
            "pwned"
        );
        // Nothing escaped into the other agent's workspace.
        assert_eq!(std::fs::read_dir(&ws_b).unwrap().count(), 0);
        assert_eq!(
            res.saved[0].container_path(),
            "/workspace/inbox/123/notes.txt"
        );

        let prompt = append_attachment_note("What is in the file?", &res);
        assert_eq!(
            prompt,
            "What is in the file?\n\n[The user attached these files:]\n\
             - /workspace/inbox/123/notes.txt\n\
             - /workspace/inbox/123/x.txt\n\
             - /workspace/inbox/123/notes-1.txt"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn oversized_and_failed_downloads_are_skipped() {
        let base = serve(HashMap::from([("/big", vec![b'x'; 2048])])).await;
        let root = temp_root();
        let client = reqwest::Client::new();
        let attachments = [
            // Declared size too large: not even requested.
            attachment(&base, "/big", "declared.bin", 4096),
            // Declared small, but the body exceeds the cap.
            attachment(&base, "/big", "lying.bin", 10),
            attachment(&base, "/missing", "gone.txt", 10),
        ];
        let res = download_attachments(&client, &root, "9", &attachments, 1024)
            .await
            .unwrap();
        assert!(res.saved.is_empty());
        let names: Vec<_> = res
            .skipped
            .iter()
            .map(|s| s.original_name.as_str())
            .collect();
        assert_eq!(names, ["declared.bin", "lying.bin", "gone.txt"]);
        assert!(res.skipped[1].reason.contains("larger than"));
        assert!(
            res.skipped[2].reason.contains("404"),
            "{}",
            res.skipped[2].reason
        );
        // No partial files are left behind.
        assert_eq!(std::fs::read_dir(root.join("inbox/9")).unwrap().count(), 0);
        let note = append_attachment_note("hi", &res);
        assert!(note.contains("could not be downloaded") && note.contains("lying.bin"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn rejects_bad_message_ids() {
        let root = temp_root();
        let client = reqwest::Client::new();
        let a = [attachment("http://127.0.0.1:1", "/x", "x", 1)];
        for id in ["", "..", "../x", "a/b"] {
            let err = download_attachments(&client, &root, id, &a, 10)
                .await
                .unwrap_err();
            assert!(matches!(err, AttachmentError::InvalidMessageId(_)), "{id}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refuses_symlinked_inbox() {
        let root = temp_root();
        let ws = root.join("ws");
        let outside = root.join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, ws.join(INBOX_DIR)).unwrap();
        let client = reqwest::Client::new();
        let a = [attachment("http://127.0.0.1:1", "/x", "x", 1)];
        let err = download_attachments(&client, &ws, "1", &a, 10)
            .await
            .unwrap_err();
        assert!(matches!(err, AttachmentError::UnsafePath(_)), "{err}");
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The message directory is replaced by a symlink to a host directory
    /// while the download is in flight (a running sandbox of the same
    /// agent can do that): the file must not be created through it.
    #[cfg(unix)]
    #[tokio::test]
    async fn directory_swapped_during_download_is_not_followed() {
        let root = temp_root();
        let ws = root.join("ws");
        let outside = root.join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        // Answers only after the swap happened.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (swapped_tx, swapped_rx) = tokio::sync::oneshot::channel::<()>();
        let (ws2, outside2) = (ws.clone(), outside.clone());
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut tmp = [0u8; 1024];
            let _ = sock.read(&mut tmp).await.unwrap();
            // The request arrived: the message directory exists by now.
            let dir = ws2.join("inbox/7");
            assert!(std::fs::symlink_metadata(&dir).unwrap().is_dir());
            std::fs::remove_dir(&dir).unwrap();
            std::os::unix::fs::symlink(&outside2, &dir).unwrap();
            let _ = swapped_tx.send(());
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nhi")
                .await;
            let _ = sock.shutdown().await;
        });
        let client = reqwest::Client::new();
        let a = [attachment(&format!("http://{addr}"), "/x", "x.txt", 2)];
        let res = download_attachments(&client, &ws, "7", &a, 10)
            .await
            .unwrap();
        swapped_rx.await.unwrap();
        assert!(res.saved.is_empty(), "{res:?}");
        assert_eq!(res.skipped.len(), 1);
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn saved_bytes_are_returned_up_to_the_keep_cap() {
        let small: Vec<u8> = (0..=255u8).cycle().take(600).collect();
        let big = vec![7u8; 2048];
        let base = serve(HashMap::from([
            ("/small", small.clone()),
            ("/big", big.clone()),
            ("/empty", Vec::new()),
        ]))
        .await;
        let root = temp_root();
        let client = reqwest::Client::new();
        let attachments = [
            attachment(&base, "/small", "small.bin", 600),
            attachment(&base, "/big", "big.bin", 2048),
            attachment(&base, "/empty", "empty.txt", 0),
        ];
        let res = download_into(&client, &root, "5", &attachments, 4096, &[], 1024)
            .await
            .unwrap();
        assert!(res.skipped.is_empty(), "{:?}", res.skipped);
        assert_eq!(res.saved.len(), 3);
        // Returned bytes equal the file contents.
        let on_disk = std::fs::read(root.join(&res.saved[0].relative_path)).unwrap();
        assert_eq!(on_disk, small);
        assert_eq!(res.saved[0].data.as_deref(), Some(on_disk.as_slice()));
        // Over the keep cap: still written in full, but not kept.
        assert_eq!(res.saved[1].data, None);
        assert_eq!(
            std::fs::read(root.join(&res.saved[1].relative_path)).unwrap(),
            big
        );
        assert_eq!(res.saved[2].data.as_deref(), Some(&[][..]));
        // Debug shows only the length, never the bytes.
        let dbg = format!("{:?}", res.saved[0]);
        assert!(dbg.contains("Some(600)"), "{dbg}");
        assert!(format!("{:?}", res.saved[1]).contains("data: None"));
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Serves one file at `path` only to requests carrying `auth` as the
    /// `Authorization` header (401 otherwise); records every request head.
    async fn serve_authorized(
        path: &'static str,
        auth: &'static str,
        body: Vec<u8>,
    ) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let (body, log) = (body.clone(), log.clone());
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 1024];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        }
                    }
                    let head = String::from_utf8_lossy(&buf).to_string();
                    log.lock().unwrap().push(head.clone());
                    let ok = head.split_whitespace().nth(1) == Some(path)
                        && head
                            .lines()
                            .any(|l| l.eq_ignore_ascii_case(&format!("authorization: {auth}")));
                    let resp = if ok {
                        let mut r = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        )
                        .into_bytes();
                        r.extend_from_slice(&body);
                        r
                    } else {
                        b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_vec()
                    };
                    let _ = sock.write_all(&resp).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        (format!("http://{addr}"), seen)
    }

    /// Maps `test-content:<id>` to `<base>/content/<id>` with a bearer
    /// token.
    struct TestAccess {
        base: String,
    }

    impl AttachmentAccess for TestAccess {
        fn resolve(&self, url: &str) -> Option<AttachmentRequest> {
            let id = url.strip_prefix("test-content:")?;
            Some(AttachmentRequest {
                url: format!("{}/content/{id}", self.base),
                headers: vec![("Authorization".into(), "Bearer tok-SECRET".into())],
            })
        }
    }

    #[tokio::test]
    async fn access_decides_url_and_headers_and_others_use_plain_get() {
        let (base, seen) =
            serve_authorized("/content/42", "Bearer tok-SECRET", b"img".to_vec()).await;
        let plain = serve(HashMap::from([("/p.txt", b"plain".to_vec())])).await;
        let root = temp_root();
        let access: Vec<Arc<dyn AttachmentAccess>> =
            vec![Arc::new(TestAccess { base: base.clone() })];
        let atts = [
            Attachment {
                filename: "photo.jpg".into(),
                url: "test-content:42".into(),
                size: 0,
            },
            attachment(&plain, "/p.txt", "p.txt", 5),
            // Recognized, but the server refuses it: skipped without the
            // token in the reason.
            Attachment {
                filename: "gone.jpg".into(),
                url: "test-content:43".into(),
                size: 0,
            },
        ];
        let client = reqwest::Client::new();
        let res = download_attachments_with(&client, &root, "L1", &atts, 1024, &access)
            .await
            .unwrap();
        let names: Vec<_> = res.saved.iter().map(|s| s.original_name.as_str()).collect();
        assert_eq!(names, ["photo.jpg", "p.txt"]);
        assert_eq!(
            std::fs::read(root.join("inbox/L1/photo.jpg")).unwrap(),
            b"img"
        );
        assert_eq!(
            std::fs::read(root.join("inbox/L1/p.txt")).unwrap(),
            b"plain"
        );
        assert_eq!(res.skipped.len(), 1);
        assert!(!res.skipped[0].reason.contains("tok-SECRET"));
        assert!(!append_attachment_note("x", &res).contains("tok-SECRET"));
        // The token only went to the access's server.
        assert_eq!(seen.lock().unwrap().len(), 2);

        // Without the access the same URL is not fetchable at all.
        let res = download_attachments(&client, &root, "L2", &atts[..1], 1024)
            .await
            .unwrap();
        assert!(res.saved.is_empty());
        assert_eq!(seen.lock().unwrap().len(), 2);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn default_keep_cap_keeps_ordinary_files() {
        let base = serve(HashMap::from([("/a", b"hello".to_vec())])).await;
        let root = temp_root();
        let client = reqwest::Client::new();
        let a = [attachment(&base, "/a", "a.txt", 5)];
        let res = download_attachments(&client, &root, "6", &a, 1024)
            .await
            .unwrap();
        assert_eq!(res.saved[0].data.as_deref(), Some(&b"hello"[..]));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn access_downloads_respect_the_size_cap() {
        let (base, _) = serve_authorized("/content/7", "Bearer tok-SECRET", vec![b'x'; 4096]).await;
        let root = temp_root();
        let access: Vec<Arc<dyn AttachmentAccess>> = vec![Arc::new(TestAccess { base })];
        let atts = [Attachment {
            filename: "big.bin".into(),
            url: "test-content:7".into(),
            // Unknown size (LINE images): the cap applies while streaming.
            size: 0,
        }];
        let res =
            download_attachments_with(&reqwest::Client::new(), &root, "L3", &atts, 1024, &access)
                .await
                .unwrap();
        assert!(res.saved.is_empty());
        assert!(
            res.skipped[0].reason.contains("larger than"),
            "{:?}",
            res.skipped
        );
        assert_eq!(std::fs::read_dir(root.join("inbox/L3")).unwrap().count(), 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn request_debug_hides_header_values() {
        let access = TestAccess {
            base: "http://x".into(),
        };
        let req = resolve_request(
            &[Arc::new(access) as Arc<dyn AttachmentAccess>],
            "test-content:1",
        );
        assert_eq!(req.url, "http://x/content/1");
        assert!(!format!("{req:?}").contains("tok-SECRET"));
        let plain = resolve_request(&[], "https://cdn.example/a");
        assert_eq!(plain.url, "https://cdn.example/a");
        assert!(plain.headers.is_empty());
    }

    #[test]
    fn note_is_omitted_without_attachments() {
        assert_eq!(append_attachment_note("hi", &InboxResult::default()), "hi");
    }
}
