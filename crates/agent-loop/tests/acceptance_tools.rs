//! Black-box acceptance tests (round 1) of the sandbox tools against the
//! core `FakeToolSandbox`: tool definitions, input validation, result
//! formatting, limits and how the tools talk to the sandbox (argv / stdin,
//! never shell interpolation). Written from the contract and the specs only.

use std::sync::Arc;
use std::time::Duration;

use agents_agent_loop::tools::{BashTool, TRUNCATION_NOTE, TextEditorTool, sandbox_tools};
use agents_core::sandbox::{SandboxError, Termination, WORKSPACE_MOUNT};
use agents_core::testing::agent_spec;
use agents_core::testing_tool_sandbox::{FakeToolSandbox, output};
use agents_core::tool::{
    DEFAULT_TOOL_EXEC_TIMEOUT, LazySandbox, Tool, ToolContext, ToolFatal, ToolOutput,
};
use agents_core::{AgentSpec, RunId};
use serde_json::{Value, json};

struct Fx {
    fake: FakeToolSandbox,
    agent: AgentSpec,
    run_id: RunId,
    lazy: LazySandbox,
    max: usize,
}

impl Fx {
    fn new() -> Self {
        Self::with(DEFAULT_TOOL_EXEC_TIMEOUT, 100 * 1024)
    }

    fn with(timeout: Duration, max: usize) -> Self {
        let fake = FakeToolSandbox::new();
        let agent = agent_spec("acc-tools");
        let run_id = RunId::new();
        let lazy = LazySandbox::new(Arc::new(fake.clone()), agent.clone(), run_id, timeout);
        Self {
            fake,
            agent,
            run_id,
            lazy,
            max,
        }
    }

    fn ctx(&self) -> ToolContext<'_> {
        ToolContext {
            agent: &self.agent,
            run_id: self.run_id,
            conversation_id: None,
            sandbox: &self.lazy,
            max_result_bytes: self.max,
        }
    }

    async fn call(&self, tool: &dyn Tool, input: Value) -> ToolOutput {
        tool.call(&self.ctx(), input)
            .await
            .unwrap_or_else(|e| panic!("unexpected fatal error: {e}"))
    }
}

fn assert_err(out: &ToolOutput, needle: &str) {
    assert!(out.is_error, "expected an error, got: {}", out.content);
    assert!(
        out.content.contains(needle),
        "expected {needle:?} in: {}",
        out.content
    );
}

// ------------------------------------------------------------ definitions

#[test]
fn definitions_are_exact_and_stable() {
    assert_eq!(
        serde_json::to_string(&BashTool.definition()).unwrap(),
        serde_json::to_string(&json!({"type": "bash_20250124", "name": "bash"})).unwrap()
    );
    assert_eq!(
        TextEditorTool.definition(),
        json!({"type": "text_editor_20250728", "name": "str_replace_based_edit_tool"})
    );
    // Byte-identical on every call (prompt cache prefix).
    for t in sandbox_tools() {
        let a = serde_json::to_vec(&t.definition()).unwrap();
        let b = serde_json::to_vec(&t.definition()).unwrap();
        assert_eq!(a, b);
        assert_eq!(t.definition()["name"], t.name());
        assert!(t.uses_sandbox());
        // Anthropic-defined tools carry only type + name.
        assert_eq!(t.definition().as_object().unwrap().len(), 2);
    }
    let names: Vec<String> = sandbox_tools()
        .iter()
        .map(|t| t.name().to_owned())
        .collect();
    assert_eq!(names.len(), 2);
    assert!(names.contains(&"bash".to_owned()));
    assert!(names.contains(&"str_replace_based_edit_tool".to_owned()));
}

// ------------------------------------------------------------ bash

#[tokio::test]
async fn bash_uses_shell_in_workspace_with_ctx_limits() {
    let f = Fx::with(Duration::from_secs(7), 4321);
    f.fake.push_output(0, "ok\n");
    let out = f.call(&BashTool, json!({"command": "ls /workspace"})).await;
    assert_eq!(out, ToolOutput::ok("ok\n"));
    let execs = f.fake.execs();
    assert_eq!(execs.len(), 1);
    assert_eq!(execs[0].request.argv, ["sh", "-c", "ls /workspace"]);
    assert_eq!(execs[0].request.workdir(), WORKSPACE_MOUNT);
    assert_eq!(execs[0].request.max_output_bytes, 4321);
    assert_eq!(execs[0].timeout, Duration::from_secs(7));
    assert_eq!(f.fake.started().len(), 1);
}

#[tokio::test]
async fn bash_does_not_pass_extra_environment_or_stdin() {
    let f = Fx::new();
    f.fake.push_output(0, "");
    f.call(&BashTool, json!({"command": "env"})).await;
    let req = &f.fake.execs()[0].request;
    assert!(req.env.is_empty(), "unexpected env: {:?}", req.env);
    assert!(req.stdin.is_none());
}

#[tokio::test]
async fn bash_timeout_message_uses_configured_timeout() {
    let f = Fx::with(Duration::from_secs(3), 100 * 1024);
    let mut o = output(0, b"partial", b"");
    o.exit_code = None;
    o.termination = Termination::TimedOut;
    f.fake.push_exec(Ok(o));
    let out = f.call(&BashTool, json!({"command": "sleep 100"})).await;
    assert_err(&out, "timed out after 3s");
}

#[tokio::test]
async fn bash_oom_is_error_mentioning_memory_limit() {
    let f = Fx::new();
    let mut o = output(137, b"", b"Killed\n");
    o.termination = Termination::ResourceLimit;
    f.fake.push_exec(Ok(o));
    let out = f.call(&BashTool, json!({"command": "eat"})).await;
    assert_err(&out, "memory limit");
}

#[tokio::test]
async fn bash_stderr_only_success_is_not_error_and_labelled() {
    let f = Fx::new();
    f.fake.push_exec(Ok(output(0, b"", b"warning: x\n")));
    let out = f.call(&BashTool, json!({"command": "x"})).await;
    assert!(!out.is_error, "{}", out.content);
    assert!(out.content.contains("warning: x"));
    assert!(
        out.content.to_lowercase().contains("stderr"),
        "{}",
        out.content
    );
    assert!(!out.content.contains("exit code"), "{}", out.content);
}

#[tokio::test]
async fn bash_nonzero_exit_reports_code_and_stderr() {
    let f = Fx::new();
    f.fake
        .push_exec(Ok(output(127, b"", b"sh: nope: not found\n")));
    let out = f.call(&BashTool, json!({"command": "nope"})).await;
    assert_err(&out, "exit code 127");
    assert!(out.content.contains("not found"));
}

#[tokio::test]
async fn bash_result_never_exceeds_cap_with_stdout_and_stderr() {
    // The sandbox caps stdout + stderr combined but labels / status lines are
    // added by the tool: the final content must still respect the cap.
    for max in [64usize, 200, 1000] {
        let f = Fx::with(DEFAULT_TOOL_EXEC_TIMEOUT, max);
        let half = vec![b'o'; max / 2];
        let mut o = output(5, &half, &vec![b'e'; max - max / 2]);
        o.truncated = true;
        f.fake.push_exec(Ok(o));
        let out = f.call(&BashTool, json!({"command": "spam"})).await;
        assert!(
            out.content.len() <= max,
            "max {max}: {} bytes",
            out.content.len()
        );
        assert!(out.content.contains(TRUNCATION_NOTE), "{}", out.content);
        assert!(out.content.contains("exit code 5"), "{}", out.content);
        assert!(out.is_error);
    }
}

#[tokio::test]
async fn bash_untruncated_but_oversized_output_is_still_capped() {
    // Even if the sandbox did not flag truncation, content over the limit is
    // cut and noted.
    let f = Fx::with(DEFAULT_TOOL_EXEC_TIMEOUT, 100);
    f.fake.push_exec(Ok(output(0, &[b'a'; 500], &[b'b'; 500])));
    let out = f.call(&BashTool, json!({"command": "x"})).await;
    assert!(out.content.len() <= 100, "{}", out.content.len());
    assert!(out.content.contains(TRUNCATION_NOTE));
}

#[tokio::test]
async fn bash_non_utf8_and_multibyte_output_does_not_panic() {
    let f = Fx::with(DEFAULT_TOOL_EXEC_TIMEOUT, 37);
    let mut bytes = "é".repeat(40).into_bytes();
    bytes.extend_from_slice(&[0xff, 0xfe, 0x00]);
    f.fake.push_exec(Ok(output(0, &bytes, &[0xc3])));
    let out = f.call(&BashTool, json!({"command": "x"})).await;
    assert!(out.content.len() <= 37);
}

#[tokio::test]
async fn bash_tiny_cap_does_not_panic() {
    for max in [0usize, 1, 5, 18] {
        let f = Fx::with(DEFAULT_TOOL_EXEC_TIMEOUT, max);
        f.fake.push_exec(Ok(output(1, b"hello world", b"err")));
        let out = f.call(&BashTool, json!({"command": "x"})).await;
        assert!(out.is_error);
    }
}

#[tokio::test]
async fn bash_restart_false_with_command_runs_command() {
    let f = Fx::new();
    f.fake.push_output(0, "hi\n");
    let out = f
        .call(&BashTool, json!({"command": "echo hi", "restart": false}))
        .await;
    assert_eq!(out, ToolOutput::ok("hi\n"));
}

#[tokio::test]
async fn bash_restart_explains_fresh_shell_without_sandbox() {
    let f = Fx::new();
    let out = f.call(&BashTool, json!({"restart": true})).await;
    assert!(!out.is_error);
    assert!(
        out.content.to_lowercase().contains("fresh"),
        "{}",
        out.content
    );
    assert!(f.fake.started().is_empty());
}

#[tokio::test]
async fn bash_invalid_inputs_are_errors_and_never_start_sandbox() {
    let f = Fx::new();
    for input in [
        Value::Null,
        json!([]),
        json!(42),
        json!({}),
        json!({"command": null}),
        json!({"command": ["ls"]}),
        json!({"command": ""}),
        json!({"cmd": "ls"}),
        json!({"restart": 1}),
    ] {
        let out = f.call(&BashTool, input.clone()).await;
        assert!(out.is_error, "{input}: {}", out.content);
        assert!(!out.content.is_empty());
    }
    assert!(!f.lazy.started());
    assert!(f.fake.started().is_empty());
    assert!(f.fake.execs().is_empty());
}

#[tokio::test]
async fn sandbox_start_failure_is_fatal_for_both_tools_and_retried() {
    let f = Fx::new();
    f.fake
        .fail_next_start(SandboxError::Unavailable("engine down".into()));
    let res = BashTool.call(&f.ctx(), json!({"command": "ls"})).await;
    assert!(matches!(res, Err(ToolFatal::Sandbox(_))), "{res:?}");

    f.fake
        .fail_next_start(SandboxError::Unavailable("engine down".into()));
    let res = TextEditorTool
        .call(&f.ctx(), json!({"command": "view", "path": "/workspace"}))
        .await;
    assert!(matches!(res, Err(ToolFatal::Sandbox(_))), "{res:?}");
}

#[tokio::test]
async fn exec_errors_are_tool_errors_not_fatal() {
    let f = Fx::new();
    f.fake
        .push_exec(Err(SandboxError::Other("exec broke".into())));
    let out = f.call(&BashTool, json!({"command": "ls"})).await;
    assert!(out.is_error);
    f.fake
        .push_exec(Err(SandboxError::Other("exec broke".into())));
    let out = f
        .call(
            &TextEditorTool,
            json!({"command": "create", "path": "/workspace/a", "file_text": "x"}),
        )
        .await;
    assert!(out.is_error);
}

// ------------------------------------------------------------ text editor

#[tokio::test]
async fn editor_rejects_bad_paths_before_starting_sandbox() {
    let f = Fx::new();
    let bad = [
        "",
        "a.txt",
        "./a.txt",
        "workspace/a",
        "~/a",
        "../workspace/a",
        "/",
        "/etc/passwd",
        "/workspace/..",
        "/workspace/../etc/passwd",
        "/workspace/a/../../etc/passwd",
        "/workspace/./../tmp/x",
        "//etc/passwd",
        "/workspacex/a",
        "/workspace-other/a",
        "/Workspace/a",
        "/tmp/../workspace/../etc",
        "/proc/self/root/etc/passwd",
        "/workspace/a\0b",
    ];
    for cmd in ["view", "create", "str_replace", "insert"] {
        for p in bad {
            let input = json!({
                "command": cmd, "path": p, "file_text": "x", "old_str": "a",
                "new_str": "b", "insert_line": 0, "insert_text": "x",
            });
            let out = f.call(&TextEditorTool, input).await;
            assert!(out.is_error, "{cmd} {p:?} accepted: {}", out.content);
        }
    }
    assert!(
        f.fake.started().is_empty(),
        "sandbox started for a bad path"
    );
    assert!(f.fake.execs().is_empty());
}

#[tokio::test]
async fn editor_accepts_workspace_paths_that_normalize_inside() {
    let f = Fx::new();
    for p in [
        "/workspace",
        "/workspace/",
        "/workspace/a/../b.txt",
        "/workspace//x",
        "/workspace/./y",
        "/workspace/..hidden",
        "/workspace/a b/ü.txt",
    ] {
        f.fake.push_output(0, "file\nx\n");
        let out = f
            .call(&TextEditorTool, json!({"command": "view", "path": p}))
            .await;
        assert!(!out.is_error, "{p:?} rejected: {}", out.content);
    }
}

#[tokio::test]
async fn editor_never_interpolates_path_or_contents() {
    let f = Fx::new();
    let evil_path = "/workspace/x'; touch /tmp/pwned; echo '$(id)`id`\".txt";
    let evil_text = "'; rm -rf / #\n$(id)\n`id`\n\\\0\u{7}%s%n";
    let marker = "touch /tmp/pwned";

    f.fake.push_output(0, "0");
    let out = f
        .call(
            &TextEditorTool,
            json!({"command": "create", "path": evil_path, "file_text": evil_text}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);

    // str_replace: read then write; new content must travel via stdin.
    f.fake.push_output(0, "AAA\n");
    f.fake.push_output(0, "1");
    let out = f
        .call(
            &TextEditorTool,
            json!({"command": "str_replace", "path": evil_path, "old_str": "AAA", "new_str": evil_text}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);

    f.fake.push_output(0, "AAA\n");
    f.fake.push_output(0, "1");
    let out = f
        .call(
            &TextEditorTool,
            json!({"command": "insert", "path": evil_path, "insert_line": 1, "insert_text": evil_text}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);

    let execs = f.fake.execs();
    assert_eq!(execs.len(), 5);
    for e in &execs {
        let argv = &e.request.argv;
        // No argv element that the shell parses as code may contain the
        // path or contents; the path must be its own argv element.
        let script_like: Vec<&String> = argv.iter().filter(|a| a.as_str() != evil_path).collect();
        for a in script_like {
            assert!(!a.contains(marker), "path interpolated: {a}");
            assert!(!a.contains("rm -rf"), "contents interpolated: {a}");
        }
        assert!(argv.iter().any(|a| a == evil_path), "path not in argv");
        assert!(e.request.env.iter().all(|(_, v)| !v.contains(marker)));
    }
    // Writes carry the contents via stdin.
    let writes: Vec<_> = execs.iter().filter(|e| e.request.stdin.is_some()).collect();
    assert_eq!(writes.len(), 3);
    for w in writes {
        let stdin = w.request.stdin.as_ref().unwrap();
        assert!(
            String::from_utf8_lossy(stdin).contains("rm -rf"),
            "contents not in stdin"
        );
    }
}

#[tokio::test]
async fn editor_undo_edit_is_unsupported_error() {
    let f = Fx::new();
    let out = f
        .call(
            &TextEditorTool,
            json!({"command": "undo_edit", "path": "/workspace/a"}),
        )
        .await;
    assert!(out.is_error);
    assert!(f.fake.started().is_empty());
}

#[tokio::test]
async fn editor_insert_uses_insert_text_parameter() {
    let f = Fx::new();
    // The legacy `new_str` parameter is not the 20250728 contract.
    let out = f
        .call(
            &TextEditorTool,
            json!({"command": "insert", "path": "/workspace/a", "insert_line": 0, "new_str": "x"}),
        )
        .await;
    assert_err(&out, "insert_text");
}

#[tokio::test]
async fn editor_invalid_parameters_describe_the_problem() {
    let f = Fx::new();
    let cases = [
        (
            json!({"command": "view", "path": "/workspace/a", "view_range": [1.5, 2]}),
            "view_range",
        ),
        (
            json!({"command": "view", "path": "/workspace/a", "view_range": ["1", "2"]}),
            "view_range",
        ),
        (
            json!({"command": "view", "path": "/workspace/a", "view_range": [1, 2, 3]}),
            "view_range",
        ),
        (
            json!({"command": "view", "path": "/workspace/a", "view_range": [-1, 2]}),
            "view_range",
        ),
        (
            json!({"command": "view", "path": "/workspace/a", "view_range": "1-2"}),
            "view_range",
        ),
        (
            json!({"command": "create", "path": "/workspace/a", "file_text": 5}),
            "file_text",
        ),
        (
            json!({"command": "insert", "path": "/workspace/a", "insert_line": "1", "insert_text": "x"}),
            "insert_line",
        ),
        (
            json!({"command": "insert", "path": "/workspace/a", "insert_line": 1.5, "insert_text": "x"}),
            "insert_line",
        ),
        (
            json!({"command": "str_replace", "path": "/workspace/a", "old_str": 1}),
            "old_str",
        ),
        (json!({"command": "VIEW", "path": "/workspace/a"}), "VIEW"),
        (json!({"command": 1, "path": "/workspace/a"}), "command"),
    ];
    for (input, needle) in cases {
        let out = f.call(&TextEditorTool, input.clone()).await;
        assert!(out.is_error, "{input} accepted: {}", out.content);
        assert!(
            out.content.contains(needle),
            "{input}: expected {needle:?} in {}",
            out.content
        );
    }
    assert!(f.fake.started().is_empty());
}

#[tokio::test]
async fn editor_view_numbers_lines_with_tab() {
    let f = Fx::new();
    f.fake.push_output(0, "file\nalpha\nbeta\n\ngamma");
    let out = f
        .call(
            &TextEditorTool,
            json!({"command": "view", "path": "/workspace/f"}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let numbered: Vec<&str> = out.content.lines().filter(|l| l.contains('\t')).collect();
    assert_eq!(numbered.len(), 4, "{}", out.content);
    for (i, (l, want)) in numbered
        .iter()
        .zip(["alpha", "beta", "", "gamma"])
        .enumerate()
    {
        let (n, text) = l.split_once('\t').unwrap();
        assert_eq!(n.trim().parse::<usize>().unwrap(), i + 1);
        assert_eq!(text, want);
    }
}

#[tokio::test]
async fn editor_view_range_selects_lines() {
    let f = Fx::new();
    let body = "file\nl1\nl2\nl3\nl4\nl5\n";
    let lines_of = |c: &str| -> Vec<String> {
        c.lines()
            .filter_map(|l| l.split_once('\t').map(|(_, t)| t.to_owned()))
            .collect()
    };

    f.fake.push_output(0, body);
    let out = f
        .call(
            &TextEditorTool,
            json!({"command": "view", "path": "/workspace/f", "view_range": [2, 4]}),
        )
        .await;
    assert_eq!(
        lines_of(&out.content),
        ["l2", "l3", "l4"],
        "{}",
        out.content
    );

    f.fake.push_output(0, body);
    let out = f
        .call(
            &TextEditorTool,
            json!({"command": "view", "path": "/workspace/f", "view_range": [4, -1]}),
        )
        .await;
    assert_eq!(lines_of(&out.content), ["l4", "l5"], "{}", out.content);

    f.fake.push_output(0, body);
    let out = f
        .call(
            &TextEditorTool,
            json!({"command": "view", "path": "/workspace/f", "view_range": [3, 3]}),
        )
        .await;
    assert_eq!(lines_of(&out.content), ["l3"], "{}", out.content);
    assert!(out.content.contains("3\tl3"));
}

#[tokio::test]
async fn editor_str_replace_reports_occurrence_count_and_writes_nothing() {
    let f = Fx::new();
    f.fake.push_output(0, "x = 1\nx = 1\nx = 1\n");
    let out = f
        .call(
            &TextEditorTool,
            json!({"command": "str_replace", "path": "/workspace/f", "old_str": "x = 1", "new_str": "y"}),
        )
        .await;
    assert_err(&out, "3");
    assert!(
        f.fake.execs().iter().all(|e| e.request.stdin.is_none()),
        "file written despite ambiguity"
    );
}

#[tokio::test]
async fn editor_str_replace_zero_occurrences_is_error() {
    let f = Fx::new();
    f.fake.push_output(0, "abc\n");
    let out = f
        .call(
            &TextEditorTool,
            json!({"command": "str_replace", "path": "/workspace/f", "old_str": "zzz", "new_str": "y"}),
        )
        .await;
    assert!(out.is_error);
    assert!(f.fake.execs().iter().all(|e| e.request.stdin.is_none()));
}

#[tokio::test]
async fn editor_str_replace_is_literal_not_regex() {
    let f = Fx::new();
    f.fake.push_output(0, "a.c\nabc\n");
    f.fake.push_output(0, "1");
    let out = f
        .call(
            &TextEditorTool,
            json!({"command": "str_replace", "path": "/workspace/f", "old_str": "a.c", "new_str": "$1\\0"}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let w = f.fake.execs()[1].request.stdin.clone().unwrap();
    assert_eq!(w, b"$1\\0\nabc\n");
}

#[tokio::test]
async fn editor_insert_at_beginning_and_end() {
    let f = Fx::new();
    f.fake.push_output(0, "a\nb\n");
    f.fake.push_output(0, "1");
    let out = f
        .call(
            &TextEditorTool,
            json!({"command": "insert", "path": "/workspace/f", "insert_line": 0, "insert_text": "top"}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(
        f.fake.execs()[1].request.stdin.as_deref(),
        Some(&b"top\na\nb\n"[..])
    );

    f.fake.push_output(0, "a\nb\n");
    f.fake.push_output(0, "1");
    let out = f
        .call(
            &TextEditorTool,
            json!({"command": "insert", "path": "/workspace/f", "insert_line": 2, "insert_text": "end\n"}),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(
        f.fake.execs()[3].request.stdin.as_deref(),
        Some(&b"a\nb\nend\n"[..])
    );
}

#[tokio::test]
async fn editor_insert_out_of_range_is_error_and_writes_nothing() {
    let f = Fx::new();
    f.fake.push_output(0, "a\nb\n");
    let out = f
        .call(
            &TextEditorTool,
            json!({"command": "insert", "path": "/workspace/f", "insert_line": 3, "insert_text": "x"}),
        )
        .await;
    assert!(out.is_error);
    assert_eq!(f.fake.execs().len(), 1);
}

#[tokio::test]
async fn editor_results_are_capped_with_note() {
    for max in [50usize, 300] {
        let f = Fx::with(DEFAULT_TOOL_EXEC_TIMEOUT, max);
        f.fake
            .push_output(0, &format!("file\n{}", "0123456789\n".repeat(500)));
        let out = f
            .call(
                &TextEditorTool,
                json!({"command": "view", "path": "/workspace/f"}),
            )
            .await;
        assert!(out.content.len() <= max, "{}", out.content.len());
        assert!(out.content.contains(TRUNCATION_NOTE));

        let mut listing = String::from("dir\n");
        for i in 0..500 {
            listing.push_str(&format!("f /workspace/file{i:04}.txt\n"));
        }
        f.fake.push_output(0, &listing);
        let out = f
            .call(
                &TextEditorTool,
                json!({"command": "view", "path": "/workspace"}),
            )
            .await;
        assert!(out.content.len() <= max, "{}", out.content.len());
        assert!(out.content.contains(TRUNCATION_NOTE));
    }
}

#[tokio::test]
async fn editor_error_messages_are_capped() {
    // A huge path in an error message must still respect the result cap.
    let f = Fx::with(DEFAULT_TOOL_EXEC_TIMEOUT, 120);
    let long = format!("/workspace/{}", "d/".repeat(2000));
    f.fake.push_exec(Ok(output(72, b"", b"")));
    let out = f
        .call(&TextEditorTool, json!({"command": "view", "path": long}))
        .await;
    assert!(out.is_error);
    assert!(out.content.len() <= 120, "{}", out.content.len());
}
