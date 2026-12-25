//! The `bash` tool (`bash_20250124`): runs one shell command in the run's
//! sandbox. Every call is a fresh `sh -c` in `/workspace`; working directory
//! changes and environment variables do not carry over between calls.

use agents_core::sandbox::{ExecRequest, Termination, ToolExecOutput};
use agents_core::tool::{Tool, ToolCategory, ToolContext, ToolFatal, ToolOutput};
use async_trait::async_trait;
use serde_json::{Value, json};

use super::{cap_output, fmt_secs};

const NAME: &str = "bash";

/// Reply to `{"restart": true}`: there is no persistent shell to restart.
pub const RESTART_MESSAGE: &str = "There is no persistent shell to restart: every bash call runs \
in a fresh shell in /workspace, so working directory changes and environment variables do not \
carry over between calls. Files in /workspace and /tmp persist for the rest of this run.";

/// Anthropic-defined bash client tool.
#[derive(Debug, Clone, Copy, Default)]
pub struct BashTool;

#[async_trait]
impl Tool for BashTool {
    fn category(&self) -> ToolCategory {
        ToolCategory::Command
    }

    fn name(&self) -> &str {
        NAME
    }

    fn definition(&self) -> Value {
        json!({"type": "bash_20250124", "name": NAME})
    }

    fn uses_sandbox(&self) -> bool {
        true
    }

    async fn call(&self, ctx: &ToolContext<'_>, input: Value) -> Result<ToolOutput, ToolFatal> {
        let command = match parse_input(&input) {
            Ok(Input::Restart) => return Ok(ToolOutput::ok(RESTART_MESSAGE)),
            Ok(Input::Command(c)) => c,
            Err(msg) => return Ok(ToolOutput::error(msg)),
        };
        let session = ctx.sandbox.session().await?;
        let timeout = ctx.sandbox.exec_timeout();
        let mut req = ExecRequest::shell(command);
        req.max_output_bytes = ctx.max_result_bytes;
        let out = match session.exec(req, timeout).await {
            Ok(out) => out,
            Err(e) => {
                tracing::warn!(run_id = %ctx.run_id, error = %e, "bash exec failed");
                return Ok(ToolOutput::error(format!(
                    "the command could not be run: {e}"
                )));
            }
        };
        Ok(format_output(&out, timeout, ctx.max_result_bytes))
    }
}

enum Input<'a> {
    Command(&'a str),
    Restart,
}

fn parse_input(input: &Value) -> Result<Input<'_>, String> {
    let Some(obj) = input.as_object() else {
        return Err("invalid input: expected an object such as {\"command\": \"ls\"}".to_owned());
    };
    match obj.get("restart") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => {}
        Some(Value::Bool(true)) => return Ok(Input::Restart),
        Some(_) => return Err("invalid input: `restart` must be a boolean".to_owned()),
    }
    match obj.get("command") {
        Some(Value::String(c)) if !c.trim().is_empty() => Ok(Input::Command(c)),
        Some(Value::String(_)) => Err("invalid input: `command` is empty".to_owned()),
        Some(_) => Err("invalid input: `command` must be a string".to_owned()),
        None => Err("invalid input: missing required parameter `command`".to_owned()),
    }
}

/// Build the tool result: stdout, labelled stderr, a truncation note, and the
/// exit status when the command did not succeed.
fn format_output(
    out: &ToolExecOutput,
    timeout: std::time::Duration,
    max_bytes: usize,
) -> ToolOutput {
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);

    let (status, is_error) = match out.termination {
        Termination::Exited => match out.exit_code {
            Some(0) => (None, false),
            Some(n) => (Some(format!("exit code {n}")), true),
            None => (Some("exit code unknown".to_owned()), true),
        },
        Termination::TimedOut => (
            Some(format!(
                "the command timed out after {} and was killed",
                fmt_secs(timeout)
            )),
            true,
        ),
        Termination::ResourceLimit => (
            Some("the command was killed because the sandbox exceeded its memory limit".to_owned()),
            true,
        ),
        Termination::Cancelled => (
            Some("the command was cancelled because the run is being stopped".to_owned()),
            true,
        ),
    };

    let mut body = String::new();
    body.push_str(&stdout);
    if !stderr.is_empty() {
        if !body.is_empty() && !body.ends_with('\n') {
            body.push('\n');
        }
        body.push_str("[stderr]\n");
        body.push_str(&stderr);
    }

    // The status line must survive truncation, so the body is capped to what
    // is left after it.
    let status_line = status.map(|s| format!("\n{s}"));
    let reserve = status_line.as_ref().map_or(0, String::len);
    let mut content = if body.is_empty() && !out.truncated {
        String::new()
    } else {
        cap_output(body, max_bytes.saturating_sub(reserve), out.truncated)
    };
    match status_line {
        Some(line) if content.is_empty() => content.push_str(line.trim_start()),
        Some(line) => {
            if content.ends_with('\n') {
                content.push_str(&line[1..]);
            } else {
                content.push_str(&line);
            }
        }
        None if content.is_empty() => content.push_str("(no output)"),
        None => {}
    }
    ToolOutput { content, is_error }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use agents_core::sandbox::SandboxError;
    use agents_core::testing_tool_sandbox::output;

    use super::*;
    use crate::tools::TRUNCATION_NOTE;
    use crate::tools::test_support::Fixture;

    #[tokio::test]
    async fn definition_is_exact() {
        assert_eq!(
            BashTool.definition(),
            json!({"type": "bash_20250124", "name": "bash"})
        );
        assert!(BashTool.uses_sandbox());
        assert_eq!(BashTool.name(), "bash");
        assert_eq!(
            BashTool.category(),
            agents_core::tool::ToolCategory::Command
        );
    }

    #[tokio::test]
    async fn runs_shell_command_with_limits() {
        let f = Fixture::new();
        f.fake.push_output(0, "hello\n");
        let out = f.call(&BashTool, json!({"command": "echo hello"})).await;
        assert_eq!(out, ToolOutput::ok("hello\n"));
        let execs = f.fake.execs();
        assert_eq!(execs.len(), 1);
        assert_eq!(execs[0].request.argv, ["sh", "-c", "echo hello"]);
        assert_eq!(execs[0].request.workdir(), "/workspace");
        assert_eq!(execs[0].request.max_output_bytes, f.max_bytes);
        assert_eq!(execs[0].timeout, f.lazy.exec_timeout());
    }

    #[tokio::test]
    async fn nonzero_exit_is_error_with_stderr() {
        let f = Fixture::new();
        f.fake.push_exec(Ok(output(2, b"partial\n", b"boom\n")));
        let out = f.call(&BashTool, json!({"command": "false"})).await;
        assert!(out.is_error);
        assert_eq!(out.content, "partial\n[stderr]\nboom\nexit code 2");
    }

    #[tokio::test]
    async fn empty_output_says_so() {
        let f = Fixture::new();
        f.fake.push_output(0, "");
        let out = f.call(&BashTool, json!({"command": "true"})).await;
        assert_eq!(out, ToolOutput::ok("(no output)"));
    }

    #[tokio::test]
    async fn timeout_and_oom_and_cancel_are_errors() {
        let f = Fixture::new();
        let mut timed_out = output(0, b"", b"");
        timed_out.exit_code = None;
        timed_out.termination = Termination::TimedOut;
        f.fake.push_exec(Ok(timed_out.clone()));
        let out = f.call(&BashTool, json!({"command": "sleep 999"})).await;
        assert!(out.is_error);
        assert!(
            out.content.contains("timed out after 120s"),
            "{}",
            out.content
        );

        timed_out.termination = Termination::ResourceLimit;
        f.fake.push_exec(Ok(timed_out.clone()));
        let out = f.call(&BashTool, json!({"command": "eat"})).await;
        assert!(out.is_error);
        assert!(out.content.contains("memory limit"), "{}", out.content);

        timed_out.termination = Termination::Cancelled;
        f.fake.push_exec(Ok(timed_out));
        let out = f.call(&BashTool, json!({"command": "x"})).await;
        assert!(out.is_error);
        assert!(out.content.contains("cancelled"));
    }

    #[tokio::test]
    async fn truncated_output_is_noted_and_capped() {
        let f = Fixture::with_max_bytes(64);
        let mut o = output(1, "a".repeat(64).as_bytes(), b"");
        o.truncated = true;
        f.fake.push_exec(Ok(o));
        let out = f.call(&BashTool, json!({"command": "yes"})).await;
        assert!(out.is_error);
        assert!(out.content.len() <= 64, "{}", out.content.len());
        assert!(out.content.contains(TRUNCATION_NOTE));
        assert!(out.content.ends_with("exit code 1"), "{}", out.content);
    }

    #[tokio::test]
    async fn restart_does_not_start_sandbox() {
        let f = Fixture::new();
        let out = f.call(&BashTool, json!({"restart": true})).await;
        assert_eq!(out, ToolOutput::ok(RESTART_MESSAGE));
        assert!(!f.lazy.started());
    }

    #[tokio::test]
    async fn invalid_input_is_fed_back_without_starting_sandbox() {
        let f = Fixture::new();
        for input in [
            json!({}),
            json!({"command": 3}),
            json!({"command": "  "}),
            json!("ls"),
            json!({"restart": "yes"}),
        ] {
            let out = f.call(&BashTool, input.clone()).await;
            assert!(out.is_error, "{input}");
            assert!(out.content.starts_with("invalid input"), "{}", out.content);
        }
        assert!(!f.lazy.started());
        assert!(f.fake.started().is_empty());
    }

    #[tokio::test]
    async fn sandbox_start_failure_is_fatal() {
        let f = Fixture::new();
        f.fake
            .fail_next_start(SandboxError::Unavailable("no engine".into()));
        let res = BashTool.call(&f.ctx(), json!({"command": "ls"})).await;
        assert!(matches!(res, Err(ToolFatal::Sandbox(_))));
    }

    #[tokio::test]
    async fn exec_error_is_tool_error() {
        let f = Fixture::new();
        f.fake
            .push_exec(Err(SandboxError::Other("container vanished".into())));
        let out = f.call(&BashTool, json!({"command": "ls"})).await;
        assert!(out.is_error);
        assert!(out.content.contains("container vanished"));
    }

    #[test]
    fn exact_cap_keeps_status_line() {
        let o = output(3, &[b'x'; 200], b"");
        let out = format_output(&o, Duration::from_secs(1), 50);
        assert!(out.content.len() <= 50);
        assert!(out.content.ends_with("exit code 3"));
    }
}
