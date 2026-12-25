//! Reading and writing files of the run's workspace from platform tools.
//!
//! Every operation is a small POSIX `sh` script executed in the sandbox
//! container. Paths are passed as argv (`"$1"`), never interpolated into the
//! script, and contents travel through stdin / stdout. A path must be
//! absolute and lie under [`WORKSPACE_MOUNT`] both lexically ([`check_path`],
//! before the container is started) and after resolving symlinks with
//! `realpath -m` inside the container ([`PRELUDE`]), so a symlink can never
//! make the platform read or write anything but the container's own files.
//! Used by the text editor tool and the Google Drive transfer tools.

use std::time::Duration;

use crate::sandbox::{ExecRequest, Termination, ToolExecOutput, WORKSPACE_MOUNT};
use crate::tool::{ToolContext, ToolFatal, ToolOutput};

// Exit codes of the in-container scripts.
pub const EXIT_UNRESOLVABLE: i64 = 70;
pub const EXIT_OUTSIDE: i64 = 71;
pub const EXIT_NOT_FOUND: i64 = 72;
pub const EXIT_IS_DIR: i64 = 73;
pub const EXIT_NOT_REGULAR: i64 = 74;
pub const EXIT_TOO_LARGE: i64 = 75;

/// Resolves `$1` (symlinks included) into `$p` and refuses anything outside
/// the workspace. The resolved path is reported on stderr on refusal.
pub const PRELUDE: &str = r#"p=$(realpath -m -- "$1") || exit 70
case "$p" in
  /workspace|/workspace/*) ;;
  *) printf '%s' "$p" >&2; exit 71 ;;
esac
"#;

/// Print a regular file of at most `$2` bytes; a larger one exits with
/// [`EXIT_TOO_LARGE`] and its size on stderr.
const READ_BYTES_BODY: &str = r#"[ -e "$p" ] || exit 72
[ -d "$p" ] && exit 73
[ -f "$p" ] || exit 74
s=$(stat -c %s -- "$p") || exit 1
[ "$s" -le "$2" ] || { printf '%s' "$s" >&2; exit 75; }
exec cat -- "$p"
"#;

/// Write stdin to the file (created with its parent directories, or
/// replaced); prints the resolved path.
const WRITE_BYTES_BODY: &str = r#"[ -d "$p" ] && exit 73
if [ -e "$p" ]; then
  [ -f "$p" ] || exit 74
fi
mkdir -p -- "$(dirname -- "$p")" || exit 1
cat > "$p" || exit 1
printf '%s' "$p"
"#;

/// Lexical check: absolute, under `/workspace` after resolving `.` / `..`,
/// and free of characters the shell scripts cannot carry (NUL, newline).
/// `param` names the input parameter in messages.
pub fn check_path(path: &str, param: &str) -> Result<(), String> {
    if path.contains('\0') || path.contains('\n') {
        return Err(format!(
            "invalid input: `{param}` contains a NUL or newline character"
        ));
    }
    if !path.starts_with('/') {
        return Err(format!(
            "invalid input: `{param}` must be an absolute path under {WORKSPACE_MOUNT}, e.g. \
             {WORKSPACE_MOUNT}/{}",
            path.trim_start_matches("./")
        ));
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    let normalized = format!("/{}", parts.join("/"));
    if normalized == WORKSPACE_MOUNT || normalized.starts_with(&format!("{WORKSPACE_MOUNT}/")) {
        Ok(())
    } else {
        Err(format!(
            "access denied: {path} is outside {WORKSPACE_MOUNT}; only files under \
             {WORKSPACE_MOUNT} can be accessed"
        ))
    }
}

/// Run `PRELUDE + body` with `path` as `$1` (and `extra` after it). A
/// successful exit returns the output; any failure is turned into an error
/// result describing it. Only a sandbox that cannot start is fatal.
pub async fn run_script(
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
        format!("{PRELUDE}{body}"),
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
            tracing::warn!(run_id = %ctx.run_id, error = %e, "workspace file exec failed");
            return Ok(Err(ToolOutput::error(format!(
                "the file operation could not be run: {e}"
            ))));
        }
    };
    let failure = match (out.termination, out.exit_code) {
        (Termination::Exited, Some(0)) => return Ok(Ok(out)),
        (Termination::TimedOut, _) => format!(
            "the file operation on {path} timed out after {}",
            fmt_secs(timeout)
        ),
        (Termination::ResourceLimit, _) => format!(
            "the file operation on {path} was killed because the sandbox exceeded its memory \
             limit"
        ),
        (Termination::Cancelled, _) => {
            "the file operation was cancelled because the run is being stopped".to_owned()
        }
        (Termination::Exited, code) => script_failure(path, code, &out.stderr),
    };
    Ok(Err(ToolOutput::error(failure)))
}

/// Error message for a script that exited with `code`.
pub fn script_failure(path: &str, code: Option<i64>, stderr: &[u8]) -> String {
    let stderr = String::from_utf8_lossy(stderr);
    let stderr = stderr.trim();
    match code {
        Some(EXIT_OUTSIDE) => format!(
            "access denied: {path} resolves to {stderr}, which is outside {WORKSPACE_MOUNT}; only \
             files under {WORKSPACE_MOUNT} can be accessed"
        ),
        Some(EXIT_NOT_FOUND) => format!("the path {path} does not exist"),
        Some(EXIT_IS_DIR) => format!("{path} is a directory, not a file"),
        Some(EXIT_NOT_REGULAR) => format!("{path} is not a regular file or directory"),
        Some(EXIT_UNRESOLVABLE) => format!("cannot resolve the path {path}: {stderr}"),
        Some(EXIT_TOO_LARGE) => format!("{path} is too large ({stderr} bytes)"),
        Some(n) if stderr.is_empty() => {
            format!("the file operation on {path} failed (exit code {n})")
        }
        Some(_) => format!("the file operation on {path} failed: {stderr}"),
        None => format!("the file operation on {path} failed: {stderr}"),
    }
}

/// Read the regular file at `path` (checked with [`check_path`] by the
/// caller) as bytes; files larger than `max_bytes` are refused.
pub async fn read_bytes(
    ctx: &ToolContext<'_>,
    path: &str,
    max_bytes: usize,
) -> Result<Result<Vec<u8>, ToolOutput>, ToolFatal> {
    let limit = max_bytes.to_string();
    let out = match run_script(
        ctx,
        READ_BYTES_BODY,
        path,
        &[&limit],
        None,
        max_bytes.saturating_add(1),
    )
    .await?
    {
        Ok(out) => out,
        Err(e) => return Ok(Err(e)),
    };
    // Second line of defence: the file grew between `stat` and `cat`.
    if out.truncated || out.stdout.len() > max_bytes {
        return Ok(Err(ToolOutput::error(format!(
            "{path} is larger than the {max_bytes}-byte limit"
        ))));
    }
    Ok(Ok(out.stdout))
}

/// Write `bytes` to `path` (checked with [`check_path`] by the caller),
/// creating missing parent directories and replacing an existing file.
/// Returns the resolved path inside the container.
pub async fn write_bytes(
    ctx: &ToolContext<'_>,
    path: &str,
    bytes: Vec<u8>,
) -> Result<Result<String, ToolOutput>, ToolFatal> {
    let out = match run_script(ctx, WRITE_BYTES_BODY, path, &[], Some(bytes), 64 * 1024).await? {
        Ok(out) => out,
        Err(e) => return Ok(Err(e)),
    };
    Ok(Ok(String::from_utf8_lossy(&out.stdout).into_owned()))
}

fn fmt_secs(d: Duration) -> String {
    if d.subsec_millis() == 0 {
        format!("{}s", d.as_secs())
    } else {
        format!("{:.1}s", d.as_secs_f64())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::RunId;
    use crate::testing::agent_spec;
    use crate::testing_tool_sandbox::{FakeToolSandbox, output};
    use crate::tool::LazySandbox;

    struct Rig {
        fake: FakeToolSandbox,
        lazy: LazySandbox,
        agent: crate::AgentSpec,
    }

    fn rig() -> Rig {
        let fake = FakeToolSandbox::new();
        let agent = agent_spec("wf");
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

    #[tokio::test]
    async fn read_passes_path_and_limit_as_arguments() {
        let r = rig();
        r.fake.push_exec(Ok(output(0, b"\0\xffbin", b"")));
        let got = read_bytes(&r.ctx(), "/workspace/a b;$(x).xlsx", 100)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got, b"\0\xffbin");
        let execs = r.fake.execs();
        let req = &execs[0].request;
        assert_eq!(&req.argv[3..], ["sh", "/workspace/a b;$(x).xlsx", "100"]);
        assert!(
            !req.argv[2].contains("a b;"),
            "path interpolated into the script"
        );
        assert_eq!(req.max_output_bytes, 101);
        assert!(req.stdin.is_none());
    }

    #[tokio::test]
    async fn read_refuses_truncated_output() {
        let r = rig();
        let mut out = output(0, &[1; 10], b"");
        out.truncated = true;
        r.fake.push_exec(Ok(out));
        let e = read_bytes(&r.ctx(), "/workspace/a", 9)
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            e.is_error && e.content.contains("9-byte limit"),
            "{}",
            e.content
        );
    }

    #[tokio::test]
    async fn read_reports_script_failures() {
        let r = rig();
        r.fake
            .push_exec(Ok(output(EXIT_TOO_LARGE, b"", b"7000000")));
        let e = read_bytes(&r.ctx(), "/workspace/a", 9)
            .await
            .unwrap()
            .unwrap_err();
        assert!(
            e.content.contains("too large (7000000 bytes)"),
            "{}",
            e.content
        );
        r.fake
            .push_exec(Ok(output(EXIT_OUTSIDE, b"", b"/etc/hostname")));
        let e = read_bytes(&r.ctx(), "/workspace/x", 9)
            .await
            .unwrap()
            .unwrap_err();
        assert!(e.content.contains("outside /workspace"), "{}", e.content);
        r.fake.push_exec(Ok(output(EXIT_IS_DIR, b"", b"")));
        let e = read_bytes(&r.ctx(), "/workspace", 9)
            .await
            .unwrap()
            .unwrap_err();
        assert!(e.content.contains("is a directory"), "{}", e.content);
    }

    #[tokio::test]
    async fn write_sends_bytes_on_stdin_and_returns_resolved_path() {
        let r = rig();
        r.fake
            .push_exec(Ok(output(0, b"/workspace/drive/f1/x.xlsx", b"")));
        let path = write_bytes(
            &r.ctx(),
            "/workspace/drive/f1/x.xlsx",
            vec![0, 159, 146, 150],
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(path, "/workspace/drive/f1/x.xlsx");
        let execs = r.fake.execs();
        let req = &execs[0].request;
        assert_eq!(req.stdin.as_deref(), Some(&[0u8, 159, 146, 150][..]));
        assert_eq!(&req.argv[3..], ["sh", "/workspace/drive/f1/x.xlsx"]);
        assert!(req.argv[2].starts_with(PRELUDE));
    }

    #[test]
    fn lexical_check_accepts_workspace_paths() {
        assert!(check_path("/workspace", "path").is_ok());
        assert!(check_path("/workspace/a/b.xlsx", "path").is_ok());
        assert!(check_path("/workspace/./a/../b", "path").is_ok());
    }

    #[test]
    fn lexical_check_refuses_everything_else() {
        for p in [
            "/etc/passwd",
            "/workspace/../etc/passwd",
            "/workspacex/a",
            "/tmp/a.xlsx",
            "workspace/a",
            "/",
        ] {
            let e = check_path(p, "path").unwrap_err();
            assert!(
                e.contains("outside /workspace") || e.contains("absolute path"),
                "{p}: {e}"
            );
        }
        assert!(
            check_path("/workspace/a\nb", "path")
                .unwrap_err()
                .contains("newline")
        );
        assert!(
            check_path("/workspace/a\0b", "dest")
                .unwrap_err()
                .contains("`dest`")
        );
    }

    #[test]
    fn failures_are_described() {
        assert!(
            script_failure("/workspace/x", Some(EXIT_OUTSIDE), b"/etc/hostname")
                .contains("resolves to /etc/hostname, which is outside /workspace")
        );
        assert!(
            script_failure("/workspace/x", Some(EXIT_TOO_LARGE), b"999")
                .contains("too large (999 bytes)")
        );
        assert!(
            script_failure("/workspace/x", Some(EXIT_NOT_FOUND), b"").contains("does not exist")
        );
    }

    #[test]
    fn scripts_take_the_path_as_an_argument_only() {
        for body in [READ_BYTES_BODY, WRITE_BYTES_BODY] {
            let script = format!("{PRELUDE}{body}");
            assert!(!script.contains("${1"), "{script}");
            assert!(script.contains(r#""$1""#));
        }
    }
}
