//! The sandbox half of git transfers (github-connector D5).
//!
//! Git runs inside the agent's sandbox, which holds no GitHub credential.
//! The platform moves only git bundles in and out, through the same
//! `sh` script mechanism as the Drive transfer tools
//! ([`agents_core::workspace_file`]): paths travel as argv, never
//! interpolated into the script, and the prelude refuses anything that does
//! not resolve under `/workspace`.
//!
//! * push: the sandbox writes a bundle of one branch to stdout;
//! * clone / fetch: the platform sends a bundle on stdin and the sandbox
//!   clones it, or fetches it into `refs/remotes/origin/*`.

use agents_core::sandbox::{ExecRequest, Termination, ToolExecOutput};
use agents_core::tool::{ToolContext, ToolFatal, ToolOutput};
use agents_core::workspace_file::{self, check_path};

use crate::scrub::scrub;

/// Not a git work tree.
pub const EXIT_NOT_GIT: i64 = 76;
/// `HEAD` is detached and no branch was given.
pub const EXIT_DETACHED: i64 = 77;
/// The branch does not exist (or has no commit).
pub const EXIT_NO_BRANCH: i64 = 78;
/// The clone target exists and is not an empty directory.
pub const EXIT_NOT_EMPTY: i64 = 79;
/// A git command failed; its stderr tail follows.
pub const EXIT_GIT_FAILED: i64 = 80;

/// The checked-out branch of the repo at `$p`.
pub const CURRENT_BRANCH_BODY: &str = r#"[ -d "$p" ] || exit 72
git -C "$p" rev-parse --is-inside-work-tree >/dev/null 2>&1 || exit 76
b=$(git -C "$p" symbolic-ref --quiet --short HEAD) || exit 77
printf '%s' "$b"
"#;

/// A bundle of `refs/heads/$2` of the repo at `$p`, on stdout. Git's own
/// progress output goes to a temporary file so it does not count against
/// the output limit; its tail is shown only on failure.
pub const BUNDLE_BODY: &str = r#"[ -d "$p" ] || exit 72
git -C "$p" rev-parse --is-inside-work-tree >/dev/null 2>&1 || exit 76
git -C "$p" rev-parse --verify --quiet "refs/heads/$2^{commit}" >/dev/null || exit 78
t=$(mktemp) || exit 1
if git -C "$p" bundle create - "refs/heads/$2" 2>"$t"; then rm -f "$t"; exit 0; fi
tail -c 2000 "$t" >&2; rm -f "$t"; exit 80
"#;

/// Clone the bundle on stdin into `$p` and point `origin` at `$2` (a URL
/// without credentials). With no stdin bytes (an empty repository) an empty
/// repo with that `origin` is created instead.
pub const CLONE_BODY: &str = r#"if [ -e "$p" ]; then
  [ -d "$p" ] || exit 79
  [ -z "$(ls -A -- "$p")" ] || exit 79
fi
mkdir -p -- "$(dirname -- "$p")" || exit 1
t=$(mktemp) || exit 1
cat > "$t" || exit 1
e=$(mktemp) || exit 1
if [ -s "$t" ]; then
  git clone --quiet -- "$t" "$p" 2>"$e" || { tail -c 2000 "$e" >&2; rm -f "$t" "$e"; exit 80; }
  git -C "$p" remote set-url origin "$2" 2>"$e" || { tail -c 2000 "$e" >&2; rm -f "$t" "$e"; exit 80; }
else
  git init --quiet -- "$p" 2>"$e" || { tail -c 2000 "$e" >&2; rm -f "$t" "$e"; exit 80; }
  git -C "$p" remote add origin "$2" 2>"$e" || { tail -c 2000 "$e" >&2; rm -f "$t" "$e"; exit 80; }
fi
rm -f "$t" "$e"
printf '%s' "$p"
"#;

/// Fetch every branch of the bundle on stdin into `refs/remotes/origin/*`
/// of the repo at `$p`; the work tree and current branch are untouched.
pub const FETCH_BODY: &str = r#"[ -d "$p" ] || exit 72
git -C "$p" rev-parse --is-inside-work-tree >/dev/null 2>&1 || exit 76
t=$(mktemp) || exit 1
cat > "$t" || exit 1
e=$(mktemp) || exit 1
git -C "$p" fetch --quiet --no-write-fetch-head -- "$t" '+refs/heads/*:refs/remotes/origin/*' 2>"$e" || { tail -c 2000 "$e" >&2; rm -f "$t" "$e"; exit 80; }
rm -f "$t" "$e"
"#;

/// Checks a branch name the way `git check-ref-format --branch` would for
/// the names an agent can reasonably use, before it reaches any git.
pub fn check_branch(branch: &str) -> Result<(), String> {
    let bad = |why: &str| Err(format!("invalid input: branch `{branch}` {why}"));
    if branch.is_empty() || branch.len() > 255 {
        return bad("must be 1 to 255 characters");
    }
    if branch.starts_with('-') || branch.starts_with('/') || branch.ends_with('/') {
        return bad("must not start with '-' or '/' or end with '/'");
    }
    if branch.ends_with('.') || branch.ends_with(".lock") || branch == "@" {
        return bad("is not a valid branch name");
    }
    if branch.contains("..") || branch.contains("//") || branch.contains("@{") {
        return bad("must not contain '..', '//' or '@{'");
    }
    if branch
        .chars()
        .any(|c| c.is_control() || c == ' ' || "~^:?*[\\".contains(c))
    {
        return bad("must not contain spaces, control characters or any of ~^:?*[\\");
    }
    if branch.split('/').any(|part| part.starts_with('.')) {
        return bad("must not have a component starting with '.'");
    }
    Ok(())
}

/// A bundle produced in the sandbox for one branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceBundle {
    pub branch: String,
    pub bytes: Vec<u8>,
}

/// The bundle of `branch` (or of the checked-out branch) of the repo at
/// `path`. More than `max_bytes` is refused.
pub async fn bundle_branch(
    ctx: &ToolContext<'_>,
    path: &str,
    branch: Option<&str>,
    max_bytes: usize,
) -> Result<Result<WorkspaceBundle, ToolOutput>, ToolFatal> {
    if let Err(e) = check_path(path, "path") {
        return Ok(Err(ToolOutput::error(e)));
    }
    let branch = match branch {
        Some(b) => b.to_owned(),
        None => {
            let out = match run(ctx, CURRENT_BRANCH_BODY, path, &[], None, 4096).await? {
                Ok(out) => out,
                Err(e) => return Ok(Err(e)),
            };
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        }
    };
    if let Err(e) = check_branch(&branch) {
        return Ok(Err(ToolOutput::error(e)));
    }
    let out = match run(
        ctx,
        BUNDLE_BODY,
        path,
        &[&branch],
        None,
        max_bytes.saturating_add(1),
    )
    .await?
    {
        Ok(out) => out,
        Err(e) => return Ok(Err(e)),
    };
    if out.truncated || out.stdout.len() > max_bytes {
        return Ok(Err(ToolOutput::error(too_large(max_bytes))));
    }
    Ok(Ok(WorkspaceBundle {
        branch,
        bytes: out.stdout,
    }))
}

/// Clone `bundle` (empty: an empty repository) into `path`, with `origin`
/// set to `origin_url`. Returns the resolved path.
pub async fn clone_bundle(
    ctx: &ToolContext<'_>,
    path: &str,
    bundle: Vec<u8>,
    origin_url: &str,
) -> Result<Result<String, ToolOutput>, ToolFatal> {
    if let Err(e) = check_path(path, "path") {
        return Ok(Err(ToolOutput::error(e)));
    }
    let out = match run(
        ctx,
        CLONE_BODY,
        path,
        &[origin_url],
        Some(bundle),
        64 * 1024,
    )
    .await?
    {
        Ok(out) => out,
        Err(e) => return Ok(Err(e)),
    };
    Ok(Ok(String::from_utf8_lossy(&out.stdout).into_owned()))
}

/// Fetch `bundle` into `refs/remotes/origin/*` of the repo at `path`.
pub async fn fetch_bundle(
    ctx: &ToolContext<'_>,
    path: &str,
    bundle: Vec<u8>,
) -> Result<Result<(), ToolOutput>, ToolFatal> {
    if let Err(e) = check_path(path, "path") {
        return Ok(Err(ToolOutput::error(e)));
    }
    match run(ctx, FETCH_BODY, path, &[], Some(bundle), 64 * 1024).await? {
        Ok(_) => Ok(Ok(())),
        Err(e) => Ok(Err(e)),
    }
}

pub fn too_large(max_bytes: usize) -> String {
    format!(
        "the repository is larger than the {} MB transfer limit; remove large files or build \
         output from the branch (e.g. add them to .gitignore and rewrite the commits) and try \
         again",
        max_bytes / (1024 * 1024)
    )
}

/// Like [`workspace_file::run_script`] (same prelude, argv passing and
/// failure handling), with this module's exit codes explained.
async fn run(
    ctx: &ToolContext<'_>,
    body: &str,
    path: &str,
    extra: &[&str],
    stdin: Option<Vec<u8>>,
    max_output_bytes: usize,
) -> Result<Result<ToolExecOutput, ToolOutput>, ToolFatal> {
    let session = ctx.sandbox.session().await?;
    let timeout = ctx.sandbox.exec_timeout();
    let mut argv = vec![
        "sh".to_owned(),
        "-c".to_owned(),
        format!("{}{body}", workspace_file::PRELUDE),
        "sh".to_owned(),
        path.to_owned(),
    ];
    argv.extend(extra.iter().map(|s| (*s).to_owned()));
    let mut req = ExecRequest::new(argv);
    req.stdin = stdin;
    req.max_output_bytes = max_output_bytes;
    let out = match session.exec(req, timeout).await {
        Ok(out) => out,
        Err(e) => {
            tracing::warn!(run_id = %ctx.run_id, error = %e, "git transfer exec failed");
            return Ok(Err(ToolOutput::error(format!(
                "the git operation could not be run: {e}"
            ))));
        }
    };
    let failure = match (out.termination, out.exit_code) {
        (Termination::Exited, Some(0)) => return Ok(Ok(out)),
        (Termination::TimedOut, _) => format!("the git operation on {path} timed out"),
        (Termination::ResourceLimit, _) => format!(
            "the git operation on {path} was killed because the sandbox exceeded its memory limit"
        ),
        (Termination::Cancelled, _) => {
            "the git operation was cancelled because the run is being stopped".to_owned()
        }
        (Termination::Exited, code) => failure(path, extra, code, &out.stderr),
    };
    Ok(Err(ToolOutput::error(failure)))
}

fn failure(path: &str, extra: &[&str], code: Option<i64>, stderr: &[u8]) -> String {
    let tail = || scrub(String::from_utf8_lossy(stderr).trim(), &[]);
    match code {
        Some(EXIT_NOT_GIT) => format!(
            "{path} is not a git repository; run `git init` there (or clone the repo with the \
             clone tool) first"
        ),
        Some(EXIT_DETACHED) => format!(
            "{path} has no branch checked out (detached HEAD); pass `branch` or check out a \
             branch first"
        ),
        Some(EXIT_NO_BRANCH) => format!(
            "branch `{}` does not exist in {path} or has no commit yet; commit first",
            extra.first().copied().unwrap_or_default()
        ),
        Some(EXIT_NOT_EMPTY) => format!(
            "{path} already exists and is not an empty directory; choose another path, or use \
             the fetch tool to update an existing clone"
        ),
        Some(EXIT_GIT_FAILED) => format!("git failed in {path}: {}", tail()),
        other => workspace_file::script_failure(path, other, stderr),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use agents_core::RunId;
    use agents_core::testing::agent_spec;
    use agents_core::testing_tool_sandbox::{FakeToolSandbox, output};
    use agents_core::tool::LazySandbox;

    use super::*;

    struct Rig {
        fake: FakeToolSandbox,
        lazy: LazySandbox,
        agent: agents_core::AgentSpec,
    }

    fn rig() -> Rig {
        let fake = FakeToolSandbox::new();
        let agent = agent_spec("gh");
        let lazy = LazySandbox::new(
            Arc::new(fake.clone()),
            agent.clone(),
            RunId::new(),
            Duration::from_secs(5),
        );
        Rig { fake, lazy, agent }
    }

    impl Rig {
        fn ctx(&self) -> ToolContext<'_> {
            ToolContext {
                agent: &self.agent,
                run_id: RunId::new(),
                conversation_id: None,
                sandbox: &self.lazy,
                max_result_bytes: 100_000,
            }
        }
    }

    const ODD: &str = "/workspace/a b;$(x)";

    #[tokio::test]
    async fn bundle_passes_path_and_branch_as_arguments() {
        let r = rig();
        r.fake.push_exec(Ok(output(0, b"BUNDLE", b"")));
        let got = bundle_branch(&r.ctx(), ODD, Some("main"), 100)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.branch, "main");
        assert_eq!(got.bytes, b"BUNDLE");
        let execs = r.fake.execs();
        assert_eq!(execs.len(), 1);
        let req = &execs[0].request;
        assert_eq!(&req.argv[3..], ["sh", ODD, "main"]);
        assert!(!req.argv[2].contains("a b;"), "path interpolated");
        assert!(req.argv[2].starts_with(workspace_file::PRELUDE));
        assert_eq!(req.max_output_bytes, 101);
        assert!(req.stdin.is_none());
    }

    #[tokio::test]
    async fn bundle_resolves_the_current_branch_first() {
        let r = rig();
        r.fake.push_exec(Ok(output(0, b"dev\n", b"")));
        r.fake.push_exec(Ok(output(0, b"B", b"")));
        let got = bundle_branch(&r.ctx(), "/workspace/p", None, 100)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.branch, "dev");
        let execs = r.fake.execs();
        assert_eq!(&execs[1].request.argv[3..], ["sh", "/workspace/p", "dev"]);

        // A current branch that would be unsafe is refused before bundling.
        let r = rig();
        r.fake.push_exec(Ok(output(0, b"-x", b"")));
        let e = bundle_branch(&r.ctx(), "/workspace/p", None, 100)
            .await
            .unwrap()
            .unwrap_err();
        assert!(e.is_error);
        assert_eq!(r.fake.execs().len(), 1);
    }

    #[tokio::test]
    async fn bundle_over_the_limit_is_refused() {
        let r = rig();
        let mut out = output(0, &[1; 3 * 1024 * 1024], b"");
        out.truncated = true;
        r.fake.push_exec(Ok(out));
        let e = bundle_branch(&r.ctx(), "/workspace/p", Some("main"), 2 * 1024 * 1024)
            .await
            .unwrap()
            .unwrap_err();
        assert!(e.content.contains("2 MB transfer limit"), "{}", e.content);
    }

    #[tokio::test]
    async fn bad_paths_and_branches_never_reach_the_sandbox() {
        let r = rig();
        for path in ["/etc", "relative", "/workspace/../etc"] {
            let e = bundle_branch(&r.ctx(), path, Some("main"), 10)
                .await
                .unwrap()
                .unwrap_err();
            assert!(e.is_error, "{path}");
            assert!(
                clone_bundle(&r.ctx(), path, vec![], "u")
                    .await
                    .unwrap()
                    .is_err()
            );
            assert!(fetch_bundle(&r.ctx(), path, vec![]).await.unwrap().is_err());
        }
        let e = bundle_branch(&r.ctx(), "/workspace/p", Some("--upload-pack=x"), 10)
            .await
            .unwrap()
            .unwrap_err();
        assert!(e.is_error);
        assert!(r.fake.execs().is_empty());
    }

    #[tokio::test]
    async fn clone_and_fetch_send_the_bundle_on_stdin() {
        let r = rig();
        r.fake
            .push_exec(Ok(output(0, b"/workspace/github/a/b", b"")));
        let got = clone_bundle(
            &r.ctx(),
            "/workspace/github/a/b",
            b"BUNDLE".to_vec(),
            "https://github.com/a/b.git",
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(got, "/workspace/github/a/b");
        r.fake.push_exec(Ok(output(0, b"", b"")));
        fetch_bundle(&r.ctx(), "/workspace/github/a/b", b"B2".to_vec())
            .await
            .unwrap()
            .unwrap();
        let execs = r.fake.execs();
        assert_eq!(
            &execs[0].request.argv[3..],
            ["sh", "/workspace/github/a/b", "https://github.com/a/b.git"]
        );
        assert_eq!(execs[0].request.stdin.as_deref(), Some(&b"BUNDLE"[..]));
        assert_eq!(&execs[1].request.argv[3..], ["sh", "/workspace/github/a/b"]);
        assert_eq!(execs[1].request.stdin.as_deref(), Some(&b"B2"[..]));
    }

    #[tokio::test]
    async fn script_exit_codes_are_explained() {
        let cases: [(i64, &str); 5] = [
            (EXIT_NOT_GIT, "is not a git repository"),
            (EXIT_DETACHED, "detached HEAD"),
            (EXIT_NO_BRANCH, "branch `main` does not exist"),
            (EXIT_NOT_EMPTY, "not an empty directory"),
            (
                EXIT_GIT_FAILED,
                "git failed in /workspace/p: fatal: boom ***",
            ),
        ];
        for (code, want) in cases {
            let r = rig();
            r.fake
                .push_exec(Ok(output(code, b"", b"fatal: boom ghs_abcdefghijklmnop\n")));
            let e = bundle_branch(&r.ctx(), "/workspace/p", Some("main"), 10)
                .await
                .unwrap()
                .unwrap_err();
            assert!(e.content.contains(want), "{code}: {}", e.content);
            assert!(!e.content.contains("ghs_abcdefghijklmnop"));
        }
    }

    #[test]
    fn branch_names() {
        for ok in ["main", "feature/x", "v1.2", "fix-123_a"] {
            assert!(check_branch(ok).is_ok(), "{ok}");
        }
        for bad in [
            "", "-f", "/a", "a/", "a..b", "a b", "a~1", "a^", "a:b", "a?", "a*", "a[", "a\\b",
            ".hidden", "x/.y", "a.lock", "a.", "@", "a@{1}", "a//b", "a\nb",
        ] {
            assert!(check_branch(bad).is_err(), "{bad:?}");
        }
    }
}
