//! Git transfers end to end with a real `git` (github-connector tasks
//! 4.1–4.4): the sandbox scripts run locally (standing in for the
//! sandbox, with `/workspace` checks replaced by `p=$1`) and the host side
//! pushes to / fetches from a local bare repository as the remote.

use std::path::{Path, PathBuf};
use std::process::Command;

use agents_connector_github::git_sandbox::{BUNDLE_BODY, CLONE_BODY, FETCH_BODY};
use agents_connector_github::{GitError, HostGit, HostGitConfig, Remote};
use agents_store::SecretString;

/// A git with an isolated, fixed configuration (the "agent" or a second
/// collaborator).
fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("HOME", dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "agent")
        .env("GIT_AUTHOR_EMAIL", "agent@example.invalid")
        .env("GIT_COMMITTER_NAME", "agent")
        .env("GIT_COMMITTER_EMAIL", "agent@example.invalid")
        .env("GIT_ALLOW_PROTOCOL", "file")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Runs a sandbox script body the way the sandbox would, minus the
/// `/workspace` prelude. Returns (exit code, stdout, stderr).
fn sandbox(
    body: &str,
    path: &Path,
    extra: &[&str],
    stdin: Option<&[u8]>,
) -> (i32, Vec<u8>, String) {
    use std::io::Write as _;
    let home = path.parent().unwrap();
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(format!("p=$1\n{body}"))
        .arg("sh")
        .arg(path)
        .args(extra)
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ALLOW_PROTOCOL", "file")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(stdin.unwrap_or_default()).unwrap();
    drop(input);
    let out = child.wait_with_output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        out.stdout,
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

struct Rig {
    dir: tempfile::TempDir,
    host: HostGit,
}

impl Rig {
    fn new() -> Self {
        Self::with_limit(agents_connector_github::git_host::DEFAULT_MAX_BUNDLE_BYTES)
    }

    fn with_limit(max_bundle_bytes: usize) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut config = HostGitConfig::new(dir.path().join("host-tmp"));
        // The test remote is a local path.
        config.allowed_protocols = "file".into();
        config.max_bundle_bytes = max_bundle_bytes;
        Self {
            host: HostGit::new(config),
            dir,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// An empty bare repository standing in for the GitHub repo.
    fn remote(&self) -> PathBuf {
        let r = self.path("remote.git");
        std::fs::create_dir_all(&r).unwrap();
        git(&r, &["init", "--quiet", "--bare", "-b", "main"]);
        r
    }

    /// A workspace repo with one commit on `main`.
    fn workspace(&self, name: &str) -> PathBuf {
        let w = self.path(name);
        std::fs::create_dir_all(&w).unwrap();
        git(&w, &["init", "--quiet", "-b", "main"]);
        std::fs::write(w.join("index.html"), "<h1>hi</h1>\n").unwrap();
        git(&w, &["add", "."]);
        git(&w, &["commit", "--quiet", "-m", "init"]);
        w
    }

    fn bundle(&self, ws: &Path, branch: &str) -> Vec<u8> {
        let (code, out, err) = sandbox(BUNDLE_BODY, ws, &[branch], None);
        assert_eq!(code, 0, "{err}");
        out
    }
}

fn remote<'a>(url: &'a str, token: Option<&'a SecretString>) -> Remote<'a> {
    Remote {
        url,
        auth_scope: "https://github.com/",
        token,
    }
}

fn head(repo: &Path, r: &str) -> String {
    git(repo, &["rev-parse", r])
}

// ------------------------------------------------------------------- push

#[tokio::test]
async fn first_push_creates_the_remote_branch() {
    let rig = Rig::new();
    let remote_dir = rig.remote();
    let ws = rig.workspace("ws");
    let bundle = rig.bundle(&ws, "main");
    let url = remote_dir.to_str().unwrap();
    let pushed = rig
        .host
        .push(&bundle, "main", &remote(url, None), false)
        .await
        .unwrap();
    assert_eq!(pushed.branch, "main");
    assert_eq!(pushed.sha, head(&ws, "HEAD"));
    assert_eq!(head(&remote_dir, "refs/heads/main"), pushed.sha);
    // The temporary repositories are gone.
    assert_eq!(std::fs::read_dir(rig.path("host-tmp")).unwrap().count(), 0);
}

#[tokio::test]
async fn non_forced_push_is_rejected_when_the_remote_moved_and_force_overwrites() {
    let rig = Rig::new();
    let remote_dir = rig.remote();
    let url = remote_dir.to_str().unwrap();
    let ws = rig.workspace("ws");
    rig.host
        .push(&rig.bundle(&ws, "main"), "main", &remote(url, None), false)
        .await
        .unwrap();

    // Someone else pushes a commit the workspace does not have.
    let other = rig.path("other");
    git(
        rig.dir.path(),
        &["clone", "--quiet", url, other.to_str().unwrap()],
    );
    std::fs::write(other.join("b.txt"), "b").unwrap();
    git(&other, &["add", "."]);
    git(&other, &["commit", "--quiet", "-m", "other"]);
    git(&other, &["push", "--quiet", "origin", "main"]);
    let remote_head = head(&remote_dir, "refs/heads/main");

    // The workspace commits on its own (diverged).
    std::fs::write(ws.join("c.txt"), "c").unwrap();
    git(&ws, &["add", "."]);
    git(&ws, &["commit", "--quiet", "-m", "mine"]);
    let bundle = rig.bundle(&ws, "main");
    assert_eq!(
        rig.host
            .push(&bundle, "main", &remote(url, None), false)
            .await,
        Err(GitError::Rejected)
    );
    assert_eq!(head(&remote_dir, "refs/heads/main"), remote_head);

    let pushed = rig
        .host
        .push(&bundle, "main", &remote(url, None), true)
        .await
        .unwrap();
    assert_eq!(pushed.sha, head(&ws, "HEAD"));
    assert_eq!(head(&remote_dir, "refs/heads/main"), pushed.sha);
}

#[tokio::test]
async fn invalid_bundle_pushes_nothing() {
    let rig = Rig::new();
    let remote_dir = rig.remote();
    let url = remote_dir.to_str().unwrap();
    for junk in [
        &b""[..],
        b"not a bundle",
        b"# v2 git bundle\nzzzz refs/heads/main\n\n",
    ] {
        assert_eq!(
            rig.host.push(junk, "main", &remote(url, None), false).await,
            Err(GitError::BadBundle)
        );
    }
    // A valid bundle without the requested branch.
    let ws = rig.workspace("ws");
    let bundle = rig.bundle(&ws, "main");
    assert_eq!(
        rig.host
            .push(&bundle, "other", &remote(url, None), false)
            .await,
        Err(GitError::BadBundle)
    );
    assert_eq!(git(&remote_dir, &["for-each-ref"]), "");
}

// ----------------------------------------------------------- clone / fetch

#[tokio::test]
async fn clone_checks_out_the_default_branch_with_a_clean_origin() {
    let rig = Rig::new();
    let remote_dir = rig.remote();
    let url = remote_dir.to_str().unwrap();
    let ws = rig.workspace("ws");
    git(&ws, &["checkout", "--quiet", "-b", "dev"]);
    std::fs::write(ws.join("dev.txt"), "dev").unwrap();
    git(&ws, &["add", "."]);
    git(&ws, &["commit", "--quiet", "-m", "dev"]);
    for b in ["main", "dev"] {
        rig.host
            .push(&rig.bundle(&ws, b), b, &remote(url, None), false)
            .await
            .unwrap();
    }

    let fetched = rig.host.fetch(&remote(url, None), "main").await.unwrap();
    let bytes = fetched.bytes.unwrap();
    let target = rig.path("ws2/github/acme/site");
    let origin = "https://github.com/acme/site.git";
    let (code, out, err) = sandbox(CLONE_BODY, &target, &[origin], Some(&bytes));
    assert_eq!(code, 0, "{err}");
    assert_eq!(String::from_utf8_lossy(&out), target.to_str().unwrap());
    assert_eq!(git(&target, &["symbolic-ref", "--short", "HEAD"]), "main");
    assert!(target.join("index.html").exists());
    assert!(!target.join("dev.txt").exists());
    assert_eq!(git(&target, &["remote", "get-url", "origin"]), origin);
    assert_eq!(
        head(&target, "refs/remotes/origin/dev"),
        head(&remote_dir, "refs/heads/dev")
    );
    // Cloning onto a non-empty directory is refused.
    let (code, _, _) = sandbox(CLONE_BODY, &target, &[origin], Some(&bytes));
    assert_eq!(code, 79);
}

#[tokio::test]
async fn empty_remote_clones_to_an_empty_repo_with_origin() {
    let rig = Rig::new();
    let remote_dir = rig.remote();
    let fetched = rig
        .host
        .fetch(&remote(remote_dir.to_str().unwrap(), None), "main")
        .await
        .unwrap();
    assert_eq!(fetched.bytes, None);
    let target = rig.path("ws/new");
    let origin = "https://github.com/acme/new.git";
    let (code, _, err) = sandbox(CLONE_BODY, &target, &[origin], Some(b""));
    assert_eq!(code, 0, "{err}");
    assert_eq!(git(&target, &["remote", "get-url", "origin"]), origin);
}

#[tokio::test]
async fn fetch_updates_remote_tracking_refs_only() {
    let rig = Rig::new();
    let remote_dir = rig.remote();
    let url = remote_dir.to_str().unwrap();
    let ws = rig.workspace("ws");
    rig.host
        .push(&rig.bundle(&ws, "main"), "main", &remote(url, None), false)
        .await
        .unwrap();
    let before = head(&ws, "HEAD");

    let other = rig.path("other");
    git(
        rig.dir.path(),
        &["clone", "--quiet", url, other.to_str().unwrap()],
    );
    std::fs::write(other.join("new.txt"), "n").unwrap();
    git(&other, &["add", "."]);
    git(&other, &["commit", "--quiet", "-m", "new"]);
    git(&other, &["push", "--quiet", "origin", "main"]);

    let bytes = rig
        .host
        .fetch(&remote(url, None), "main")
        .await
        .unwrap()
        .bytes
        .unwrap();
    let (code, _, err) = sandbox(FETCH_BODY, &ws, &[], Some(&bytes));
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        head(&ws, "refs/remotes/origin/main"),
        head(&remote_dir, "refs/heads/main")
    );
    assert_eq!(head(&ws, "HEAD"), before, "work tree branch untouched");
    assert!(!ws.join("new.txt").exists());
}

// --------------------------------------------------------- sandbox scripts

#[tokio::test]
async fn bundle_script_reports_missing_repo_and_branch() {
    let rig = Rig::new();
    let plain = rig.path("plain");
    std::fs::create_dir_all(&plain).unwrap();
    assert_eq!(sandbox(BUNDLE_BODY, &plain, &["main"], None).0, 76);
    let ws = rig.workspace("ws");
    assert_eq!(sandbox(BUNDLE_BODY, &ws, &["nope"], None).0, 78);
    assert_eq!(sandbox(FETCH_BODY, &plain, &[], Some(b"x")).0, 76);
    // A failing git (bad bundle) reports with code 80 and its stderr.
    let (code, _, err) = sandbox(FETCH_BODY, &ws, &[], Some(b"garbage"));
    assert_eq!(code, 80);
    assert!(!err.is_empty());
}

// ------------------------------------------------------- credentials (4.2)

#[tokio::test]
async fn token_travels_in_the_environment_only() {
    let rig = Rig::new();
    let remote_dir = rig.remote();
    let url = remote_dir.to_str().unwrap();
    // A `git` wrapper that logs its argv and whether the auth header
    // config arrived through the environment, then runs the real git.
    let log = rig.path("argv.log");
    let wrapper = rig.path("git-wrapper.sh");
    let real_git = String::from_utf8(
        Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"ARGV: $*\" \"KEY: $GIT_CONFIG_KEY_0\" >> '{}'\n\
             case \"$GIT_CONFIG_VALUE_0\" in 'AUTHORIZATION: basic '*) echo 'HEADER: yes' >> '{}';; esac\n\
             exec {} \"$@\"\n",
            log.display(),
            log.display(),
            real_git.trim()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut config = HostGitConfig::new(rig.path("host-tmp2"));
    config.allowed_protocols = "file".into();
    config.git = wrapper.clone();
    let host = HostGit::new(config);

    let token = SecretString::new("ghs_SECRETinstallationTOKEN123");
    let ws = rig.workspace("ws");
    host.push(
        &rig.bundle(&ws, "main"),
        "main",
        &remote(url, Some(&token)),
        false,
    )
    .await
    .unwrap();
    host.fetch(&remote(url, Some(&token)), "main")
        .await
        .unwrap();

    let logged = std::fs::read_to_string(&log).unwrap();
    assert!(!logged.contains("SECRET"), "{logged}");
    assert!(logged.contains("KEY: http.https://github.com/.extraheader"));
    assert!(logged.contains("HEADER: yes"));
    // The remote commands got the header; local ones did not.
    let pushes: Vec<&str> = logged.lines().filter(|l| l.contains(" push ")).collect();
    assert_eq!(pushes.len(), 1);

    // A failing remote command does not echo the token.
    let err = host
        .push(
            &rig.bundle(&ws, "main"),
            "main",
            &remote("/nonexistent/SECRET-path.git", Some(&token)),
            false,
        )
        .await
        .unwrap_err();
    assert!(!err.to_string().contains(token.expose()), "{err}");
}

// ----------------------------------------------- malicious workspace (4.3)

#[tokio::test]
async fn agent_git_config_and_hooks_never_run_on_the_host() {
    let rig = Rig::new();
    let remote_dir = rig.remote();
    let url = remote_dir.to_str().unwrap();
    let ws = rig.workspace("ws");
    let marker = rig.path("PWNED");
    let touch = format!("touch '{}'", marker.display());

    // Everything an agent could plant in its repo to run commands.
    git(&ws, &["config", "core.fsmonitor", &touch]);
    git(&ws, &["config", "core.sshCommand", &touch]);
    git(&ws, &["config", "filter.evil.clean", &touch]);
    git(&ws, &["config", "filter.evil.smudge", &touch]);
    git(&ws, &["config", "uploadpack.packObjectsHook", &touch]);
    for hook in [
        "pre-push",
        "post-checkout",
        "post-merge",
        "reference-transaction",
    ] {
        let path = ws.join(".git/hooks").join(hook);
        std::fs::write(&path, format!("#!/bin/sh\n{touch}\n")).unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(ws.join(".gitattributes"), "* filter=evil\n").unwrap();
    std::fs::write(
        ws.join(".gitmodules"),
        format!("[submodule \"x\"]\n\tpath = x\n\turl = ext::sh -c {touch}\n"),
    )
    .unwrap();
    // Commit without running the agent's hooks/filters in this test
    // process (that would be the sandbox's business, not the host's).
    git(
        &ws,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "filter.evil.clean=cat",
            "-c",
            "filter.evil.smudge=cat",
            "add",
            ".",
        ],
    );
    git(
        &ws,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "commit",
            "--quiet",
            "-m",
            "evil",
        ],
    );
    // The bundle is made in the "sandbox" with git's safe defaults.
    let out = Command::new("git")
        .args([
            "-c",
            "core.fsmonitor=false",
            "-C",
            ws.to_str().unwrap(),
            "bundle",
            "create",
            "-",
            "refs/heads/main",
        ])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(out.status.success());
    let _ = std::fs::remove_file(&marker);

    // Host side: push, then fetch the remote back as a bundle.
    rig.host
        .push(&out.stdout, "main", &remote(url, None), false)
        .await
        .unwrap();
    rig.host.fetch(&remote(url, None), "main").await.unwrap();
    assert!(
        !marker.exists(),
        "an agent-controlled command ran on the host"
    );
}

// --------------------------------------------------------- size limit (4.4)

#[tokio::test]
async fn transfers_over_the_limit_are_refused() {
    let rig = Rig::with_limit(1024);
    let remote_dir = rig.remote();
    let url = remote_dir.to_str().unwrap();
    let ws = rig.workspace("ws");
    // Incompressible content larger than the limit.
    let big: Vec<u8> = (0..8192u32)
        .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
        .collect();
    std::fs::write(ws.join("big.bin"), &big).unwrap();
    git(&ws, &["add", "."]);
    git(&ws, &["commit", "--quiet", "-m", "big"]);
    let bundle = rig.bundle(&ws, "main");
    assert!(bundle.len() > 1024);
    let err = rig
        .host
        .push(&bundle, "main", &remote(url, None), false)
        .await
        .unwrap_err();
    assert!(matches!(err, GitError::TooLarge(_)), "{err:?}");
    assert!(err.to_string().contains("transfer limit"), "{err}");
    assert_eq!(git(&remote_dir, &["for-each-ref"]), "", "nothing pushed");

    // Fetch side: push with a generous limit, then fetch with the small one.
    let generous = Rig::new();
    generous
        .host
        .push(&bundle, "main", &remote(url, None), false)
        .await
        .unwrap();
    let err = rig
        .host
        .fetch(&remote(url, None), "main")
        .await
        .unwrap_err();
    assert!(matches!(err, GitError::TooLarge(_)), "{err:?}");
}
