//! The host half of git transfers (github-connector D5).
//!
//! The platform never runs git against an agent's `.git`: a bundle from
//! the sandbox is only data. Each operation gets a fresh, platform-owned
//! temporary bare repository that is deleted afterwards, and every git
//! process runs with a fixed environment:
//!
//! * no system or global config, `HOME` inside the temporary directory, no
//!   terminal prompts, no credential helper;
//! * hooks disabled (`core.hooksPath=/dev/null`), `core.fsmonitor` off,
//!   `transfer.fsckObjects` on;
//! * remote protocols limited (`GIT_ALLOW_PROTOCOL`, HTTPS in production;
//!   reading the bundle file is the only local access);
//! * the token, when one is needed, in an `http.extraheader` passed through
//!   `GIT_CONFIG_COUNT` — never in the URL or argv.
//!
//! A semaphore limits concurrent transfers (bundles are held in memory).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use agents_store::SecretString;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use tokio::process::Command;
use tokio::sync::Semaphore;

use crate::scrub::scrub;

/// Default size limit of one transfer (github-connector spec: 100 MB).
pub const DEFAULT_MAX_BUNDLE_BYTES: usize = 100 * 1024 * 1024;
/// Default number of concurrent transfers on the platform.
pub const DEFAULT_MAX_CONCURRENT: usize = 4;
/// Default time limit of one git command.
pub const DEFAULT_GIT_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone)]
pub struct HostGitConfig {
    /// The `git` executable.
    pub git: PathBuf,
    /// Parent of the per-operation temporary directories (platform-private).
    pub tmp_root: PathBuf,
    /// Protocols git may use for the remote (`GIT_ALLOW_PROTOCOL`).
    pub allowed_protocols: String,
    pub max_bundle_bytes: usize,
    pub max_concurrent: usize,
    pub timeout: Duration,
}

impl HostGitConfig {
    pub fn new(tmp_root: PathBuf) -> Self {
        Self {
            git: PathBuf::from("git"),
            tmp_root,
            allowed_protocols: "https".into(),
            max_bundle_bytes: DEFAULT_MAX_BUNDLE_BYTES,
            max_concurrent: DEFAULT_MAX_CONCURRENT,
            timeout: DEFAULT_GIT_TIMEOUT,
        }
    }
}

/// Where to push to or fetch from, and with what credential.
#[derive(Clone)]
pub struct Remote<'a> {
    /// Remote URL without credentials, e.g.
    /// `https://github.com/acme/site.git`.
    pub url: &'a str,
    /// Prefix the auth header applies to, e.g. `https://github.com/`.
    pub auth_scope: &'a str,
    /// Installation token (`None` for tests with an unauthenticated remote).
    pub token: Option<&'a SecretString>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GitError {
    /// The remote refused a non-forced update because it has commits the
    /// bundle does not.
    #[error(
        "the push was rejected because the remote branch has commits that are not in the workspace"
    )]
    Rejected,
    /// The data is not a valid bundle.
    #[error("the workspace did not produce a valid git bundle")]
    BadBundle,
    #[error("{0}")]
    TooLarge(String),
    /// Anything else; the message is scrubbed of credentials.
    #[error("{0}")]
    Failed(String),
}

/// Result of a successful push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pushed {
    pub branch: String,
    /// The commit the remote branch now points to.
    pub sha: String,
}

/// Bundle of a remote repository; `None` bytes for an empty repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetched {
    pub bytes: Option<Vec<u8>>,
}

pub struct HostGit {
    config: HostGitConfig,
    permits: Arc<Semaphore>,
}

impl HostGit {
    pub fn new(config: HostGitConfig) -> Self {
        let permits = Arc::new(Semaphore::new(config.max_concurrent.max(1)));
        Self { config, permits }
    }

    pub fn max_bundle_bytes(&self) -> usize {
        self.config.max_bundle_bytes
    }

    /// Push `branch` of `bundle` to the same branch of `remote`
    /// (`force`: overwrite whatever the remote has).
    pub async fn push(
        &self,
        bundle: &[u8],
        branch: &str,
        remote: &Remote<'_>,
        force: bool,
    ) -> Result<Pushed, GitError> {
        crate::git_sandbox::check_branch(branch).map_err(GitError::Failed)?;
        if bundle.len() > self.config.max_bundle_bytes {
            return Err(GitError::TooLarge(crate::git_sandbox::too_large(
                self.config.max_bundle_bytes,
            )));
        }
        let _permit = self.permits.acquire().await.map_err(|_| closed())?;
        let work = self.workdir()?;
        let repo = work.path().join("repo.git");
        let bundle_path = work.path().join("in.bundle");
        tokio::fs::write(&bundle_path, bundle)
            .await
            .map_err(|e| GitError::Failed(format!("cannot stage the bundle: {}", e.kind())))?;
        let run = Runner::new(&self.config, work.path(), remote);
        run.git(None, &["init", "--quiet", "--bare", path_str(&repo)?])
            .await?;
        // Only the bundle file is read locally.
        if run
            .local(
                &repo,
                &["bundle", "verify", "--quiet", path_str(&bundle_path)?],
            )
            .await
            .is_err()
        {
            return Err(GitError::BadBundle);
        }
        let refspec = format!("refs/heads/{branch}:refs/heads/{branch}");
        run.local(
            &repo,
            &[
                "fetch",
                "--quiet",
                "--no-write-fetch-head",
                path_str(&bundle_path)?,
                &refspec,
            ],
        )
        .await
        .map_err(|_| GitError::BadBundle)?;
        let sha = run
            .local(
                &repo,
                &[
                    "rev-parse",
                    "--verify",
                    &format!("refs/heads/{branch}^{{commit}}"),
                ],
            )
            .await?
            .trim()
            .to_owned();
        let push_spec = format!(
            "{}refs/heads/{branch}:refs/heads/{branch}",
            if force { "+" } else { "" }
        );
        match run
            .remote(
                &repo,
                &["push", "--porcelain", "--", remote.url, &push_spec],
            )
            .await
        {
            Ok(_) => Ok(Pushed {
                branch: branch.to_owned(),
                sha,
            }),
            Err(GitError::Failed(msg)) if is_rejection(&msg) => Err(GitError::Rejected),
            Err(e) => Err(e),
        }
    }

    /// Every branch of `remote` as one bundle whose `HEAD` is
    /// `default_branch` (or the first branch if that one is missing).
    pub async fn fetch(
        &self,
        remote: &Remote<'_>,
        default_branch: &str,
    ) -> Result<Fetched, GitError> {
        let _permit = self.permits.acquire().await.map_err(|_| closed())?;
        let work = self.workdir()?;
        let repo = work.path().join("repo.git");
        let run = Runner::new(&self.config, work.path(), remote);
        run.git(None, &["init", "--quiet", "--bare", path_str(&repo)?])
            .await?;
        run.remote(
            &repo,
            &[
                "fetch",
                "--quiet",
                "--no-write-fetch-head",
                "--",
                remote.url,
                "+refs/heads/*:refs/heads/*",
            ],
        )
        .await?;
        let heads = run
            .local(
                &repo,
                &["for-each-ref", "--format=%(refname)", "refs/heads/"],
            )
            .await?;
        let heads: Vec<&str> = heads.lines().filter(|l| !l.is_empty()).collect();
        let Some(first) = heads.first() else {
            return Ok(Fetched { bytes: None });
        };
        let wanted = format!("refs/heads/{default_branch}");
        let head = if heads.contains(&wanted.as_str()) {
            wanted.as_str()
        } else {
            first
        };
        run.local(&repo, &["symbolic-ref", "HEAD", head]).await?;
        let out = work.path().join("out.bundle");
        run.local(
            &repo,
            &["bundle", "create", "--quiet", path_str(&out)?, "--all"],
        )
        .await?;
        let size = tokio::fs::metadata(&out)
            .await
            .map_err(|e| GitError::Failed(format!("cannot read the bundle: {}", e.kind())))?
            .len();
        if size > self.config.max_bundle_bytes as u64 {
            return Err(GitError::TooLarge(crate::git_sandbox::too_large(
                self.config.max_bundle_bytes,
            )));
        }
        let bytes = tokio::fs::read(&out)
            .await
            .map_err(|e| GitError::Failed(format!("cannot read the bundle: {}", e.kind())))?;
        Ok(Fetched { bytes: Some(bytes) })
    }

    fn workdir(&self) -> Result<tempfile::TempDir, GitError> {
        std::fs::create_dir_all(&self.config.tmp_root)
            .and_then(|()| {
                tempfile::Builder::new()
                    .prefix("github-")
                    .tempdir_in(&self.config.tmp_root)
            })
            .map_err(|e| GitError::Failed(format!("cannot create a work directory: {}", e.kind())))
    }
}

fn closed() -> GitError {
    GitError::Failed("the platform is shutting down".into())
}

fn path_str(p: &Path) -> Result<&str, GitError> {
    p.to_str()
        .ok_or_else(|| GitError::Failed("work directory path is not UTF-8".into()))
}

fn is_rejection(msg: &str) -> bool {
    msg.contains("[rejected]")
        || msg.contains("non-fast-forward")
        || msg.contains("fetch first")
        || msg.contains("(rejected)")
}

/// Runs git with the fixed environment of this module.
struct Runner<'a> {
    config: &'a HostGitConfig,
    home: &'a Path,
    remote: &'a Remote<'a>,
}

impl<'a> Runner<'a> {
    fn new(config: &'a HostGitConfig, home: &'a Path, remote: &'a Remote<'a>) -> Self {
        Self {
            config,
            home,
            remote,
        }
    }

    /// A git command that only touches local files (the temporary repo and
    /// the bundle file).
    async fn local(&self, repo: &Path, args: &[&str]) -> Result<String, GitError> {
        self.git(Some(repo), args).await
    }

    /// A git command that talks to the remote, with the token header.
    async fn remote(&self, repo: &Path, args: &[&str]) -> Result<String, GitError> {
        self.exec(Some(repo), args, true).await
    }

    async fn git(&self, repo: Option<&Path>, args: &[&str]) -> Result<String, GitError> {
        self.exec(repo, args, false).await
    }

    async fn exec(
        &self,
        repo: Option<&Path>,
        args: &[&str],
        with_remote: bool,
    ) -> Result<String, GitError> {
        let mut cmd = Command::new(&self.config.git);
        cmd.env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", "")
            .env("SSH_ASKPASS", "")
            .env("LC_ALL", "C")
            // Local commands may only read files (the bundle); remote ones
            // only use the configured protocols.
            .env(
                "GIT_ALLOW_PROTOCOL",
                if with_remote {
                    self.config.allowed_protocols.as_str()
                } else {
                    "file"
                },
            )
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "credential.helper=",
                "-c",
                "transfer.fsckObjects=true",
                "-c",
                "protocol.ext.allow=never",
                "-c",
                "advice.detachedHead=false",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(repo) = repo {
            cmd.arg("--git-dir").arg(repo);
        }
        let mut known: Vec<&str> = Vec::new();
        if with_remote && let Some(token) = self.remote.token {
            let basic = STANDARD.encode(format!("x-access-token:{}", token.expose()));
            cmd.env("GIT_CONFIG_COUNT", "1")
                .env(
                    "GIT_CONFIG_KEY_0",
                    format!("http.{}.extraheader", self.remote.auth_scope),
                )
                .env(
                    "GIT_CONFIG_VALUE_0",
                    format!("AUTHORIZATION: basic {basic}"),
                );
            known.push(token.expose());
        }
        cmd.args(args);
        let out = tokio::time::timeout(self.config.timeout, cmd.output())
            .await
            .map_err(|_| GitError::Failed("git took too long and was stopped".into()))?
            .map_err(|e| GitError::Failed(format!("cannot run git: {}", e.kind())))?;
        if out.status.success() {
            return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
        }
        let mut text = String::from_utf8_lossy(&out.stderr).into_owned();
        text.push('\n');
        text.push_str(&String::from_utf8_lossy(&out.stdout));
        let text = scrub(text.trim(), &known);
        let tail: String = text
            .chars()
            .rev()
            .take(2000)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        Err(GitError::Failed(format!("git {} failed: {tail}", args[0])))
    }
}
