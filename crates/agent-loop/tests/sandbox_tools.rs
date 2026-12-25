//! Docker integration tests of the sandbox tools (agent-tool-loop task 6.2)
//! against `DockerToolSandbox` and the tool image `agents-tools:dev` (built
//! from `images/tools` when missing). Skipped when Docker is not available.

use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Once};
use std::time::Duration;

use agents_agent_loop::tools::{BashTool, TRUNCATION_NOTE, TextEditorTool, sandbox_tools};
use agents_core::testing::agent_spec;
use agents_core::tool::{
    DEFAULT_TOOL_EXEC_TIMEOUT, LazySandbox, Tool, ToolContext, ToolFatal, ToolOutput,
};
use agents_core::{AgentSpec, RunId};
use agents_sandbox::{DockerToolSandbox, LABEL_INSTANCE, SandboxConfig};
use serde_json::{Value, json};

const TOOL_IMAGE: &str = "agents-tools:dev";
const MAX_RESULT_BYTES: usize = 100 * 1024;

fn docker_available() -> bool {
    Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn image_present(image: &str) -> bool {
    Command::new("docker")
        .args(["image", "inspect", image])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn build_tool_image() {
    static BUILD: Once = Once::new();
    BUILD.call_once(|| {
        if image_present(TOOL_IMAGE) {
            return;
        }
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../images/tools");
        eprintln!("building {TOOL_IMAGE} from {}", dir.display());
        let status = Command::new("docker")
            .args(["build", "-q", "-t", TOOL_IMAGE])
            .arg(&dir)
            .status();
        assert!(
            status.is_ok_and(|s| s.success()),
            "cannot build {TOOL_IMAGE}; run `docker build -t {TOOL_IMAGE} images/tools`"
        );
    });
}

/// One run's sandbox: a `DockerToolSandbox` with its own instance label and
/// network, wrapped in a `LazySandbox`. Removes its containers on drop.
struct Harness {
    agent: AgentSpec,
    run_id: RunId,
    lazy: Option<LazySandbox>,
    prefix: String,
    network: String,
    max_result_bytes: usize,
    _data_dir: tempfile::TempDir,
}

impl Harness {
    /// `None` (test skipped) when Docker is not available.
    fn new() -> Option<Self> {
        Self::with(DEFAULT_TOOL_EXEC_TIMEOUT, MAX_RESULT_BYTES)
    }

    fn with(exec_timeout: Duration, max_result_bytes: usize) -> Option<Self> {
        if !docker_available() {
            eprintln!("skipping: Docker is not available");
            return None;
        }
        build_tool_image();
        let prefix = format!("tl{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let data_dir = tempfile::tempdir().unwrap();
        let mut config = SandboxConfig::new(TOOL_IMAGE, data_dir.path());
        config.runtime = agents_sandbox::test_runtime();
        config.network = format!("agents-tl-{prefix}");
        config.instance = prefix.clone();
        let network = config.network.clone();
        let sandbox = Arc::new(DockerToolSandbox::connect(config).unwrap());
        let mut agent = agent_spec(&format!("{prefix}-a"));
        agent.workspace_dir = data_dir.path().join("agents").join("a").join("workspace");
        let run_id = RunId::new();
        let lazy = LazySandbox::new(sandbox, agent.clone(), run_id, exec_timeout);
        Some(Self {
            agent,
            run_id,
            lazy: Some(lazy),
            prefix,
            network,
            max_result_bytes,
            _data_dir: data_dir,
        })
    }

    fn lazy(&self) -> &LazySandbox {
        self.lazy.as_ref().unwrap()
    }

    fn ctx(&self) -> ToolContext<'_> {
        ToolContext {
            agent: &self.agent,
            run_id: self.run_id,
            conversation_id: None,
            sandbox: self.lazy(),
            max_result_bytes: self.max_result_bytes,
        }
    }

    async fn call(&self, tool: &dyn Tool, input: Value) -> ToolOutput {
        tool.call(&self.ctx(), input)
            .await
            .unwrap_or_else(|e| panic!("fatal tool error: {e}"))
    }

    async fn bash(&self, command: &str) -> ToolOutput {
        self.call(&BashTool, json!({ "command": command })).await
    }

    async fn edit(&self, input: Value) -> ToolOutput {
        self.call(&TextEditorTool, input).await
    }

    fn containers(&self) -> Vec<String> {
        let label = format!("label={LABEL_INSTANCE}={}", self.prefix);
        let out = Command::new("docker")
            .args(["ps", "-aq", "--filter", &label])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .map(str::to_owned)
            .collect()
    }

    async fn stop(mut self) {
        if let Some(lazy) = self.lazy.take() {
            lazy.stop().await.unwrap();
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        for id in self.containers() {
            let _ = Command::new("docker").args(["rm", "-f", &id]).output();
        }
        let _ = Command::new("docker")
            .args(["network", "rm", &self.network])
            .output();
    }
}

fn assert_ok(out: &ToolOutput) {
    assert!(!out.is_error, "unexpected error: {}", out.content);
}

fn assert_err(out: &ToolOutput, needle: &str) {
    assert!(out.is_error, "expected an error, got: {}", out.content);
    assert!(
        out.content.contains(needle),
        "expected {needle:?} in: {}",
        out.content
    );
}

// ------------------------------------------------------------------ bash

#[tokio::test]
async fn bash_returns_command_output() {
    let Some(h) = Harness::new() else { return };
    let out = h.bash("echo hello; pwd; id -u").await;
    let uid = expected_container_uid();
    assert_eq!(out, ToolOutput::ok(format!("hello\n/workspace\n{uid}\n")));
    // Files persist between calls; working directory does not.
    assert_ok(&h.bash("mkdir sub && cd sub && echo hi > f.txt").await);
    let out = h.bash("pwd; cat sub/f.txt").await;
    assert_eq!(out, ToolOutput::ok("/workspace\nhi\n"));
    h.stop().await;
}

#[tokio::test]
async fn bash_nonzero_exit_is_error_with_stderr() {
    let Some(h) = Harness::new() else { return };
    let out = h.bash("echo out; echo oops >&2; exit 3").await;
    assert!(out.is_error);
    assert!(out.content.contains("out\n"), "{}", out.content);
    assert!(out.content.contains("[stderr]\noops"), "{}", out.content);
    assert!(out.content.ends_with("exit code 3"), "{}", out.content);
    let out = h.bash("ls /does-not-exist").await;
    assert_err(&out, "exit code 2");
    assert!(out.content.contains("No such file"), "{}", out.content);
    h.stop().await;
}

#[tokio::test]
async fn bash_timeout_is_reported() {
    let Some(h) = Harness::with(Duration::from_secs(2), MAX_RESULT_BYTES) else {
        return;
    };
    let out = h.bash("echo before; sleep 30").await;
    assert_err(&out, "timed out after 2s");
    // The sandbox is still usable afterwards.
    assert_eq!(h.bash("echo after").await, ToolOutput::ok("after\n"));
    h.stop().await;
}

#[tokio::test]
async fn bash_output_is_truncated() {
    let Some(h) = Harness::with(DEFAULT_TOOL_EXEC_TIMEOUT, 1000) else {
        return;
    };
    let out = h.bash("head -c 200000 /dev/zero | tr '\\0' a").await;
    assert!(!out.is_error, "{}", out.content);
    assert!(out.content.len() <= 1000, "{}", out.content.len());
    assert!(out.content.ends_with(TRUNCATION_NOTE), "{}", out.content);
    assert!(out.content.starts_with("aaaa"));
    h.stop().await;
}

// ----------------------------------------------------------- text editor

#[tokio::test]
async fn editor_create_view_replace_insert_round_trip() {
    let Some(h) = Harness::new() else { return };
    let path = "/workspace/dir/sub/notes.txt";
    let out = h
        .edit(json!({"command": "create", "path": path, "file_text": "alpha\nbeta\ngamma\n"}))
        .await;
    assert_eq!(out, ToolOutput::ok(format!("File created: {path}")));
    // Visible on the host workspace and to bash.
    let host = h.agent.workspace_dir.join("dir/sub/notes.txt");
    assert_eq!(
        std::fs::read_to_string(&host).unwrap(),
        "alpha\nbeta\ngamma\n"
    );
    assert_eq!(
        h.bash(&format!("cat {path}")).await,
        ToolOutput::ok("alpha\nbeta\ngamma\n")
    );

    let out = h.edit(json!({"command": "view", "path": path})).await;
    assert_ok(&out);
    assert!(
        out.content
            .contains("     1\talpha\n     2\tbeta\n     3\tgamma\n"),
        "{}",
        out.content
    );
    let out = h
        .edit(json!({"command": "view", "path": path, "view_range": [2, -1]}))
        .await;
    assert_ok(&out);
    assert!(out.content.contains("     2\tbeta\n     3\tgamma\n"));
    assert!(!out.content.contains("alpha"));

    let out = h
        .edit(json!({"command": "str_replace", "path": path, "old_str": "beta", "new_str": "BETA\nbeta2"}))
        .await;
    assert_ok(&out);
    assert!(out.content.contains("     2\tBETA\n"), "{}", out.content);
    assert_eq!(
        std::fs::read_to_string(&host).unwrap(),
        "alpha\nBETA\nbeta2\ngamma\n"
    );

    let out = h
        .edit(json!({"command": "insert", "path": path, "insert_line": 0, "insert_text": "top\n"}))
        .await;
    assert_ok(&out);
    let out = h
        .edit(json!({"command": "insert", "path": path, "insert_line": 5, "insert_text": "end"}))
        .await;
    assert_ok(&out);
    assert_eq!(
        std::fs::read_to_string(&host).unwrap(),
        "top\nalpha\nBETA\nbeta2\ngamma\nend\n"
    );

    // Overwrite keeps working.
    let out = h
        .edit(json!({"command": "create", "path": path, "file_text": "new"}))
        .await;
    assert_eq!(out, ToolOutput::ok(format!("File overwritten: {path}")));
    assert_eq!(std::fs::read_to_string(&host).unwrap(), "new");

    // Directory listing: two levels, hidden entries excluded.
    assert_ok(
        &h.bash("mkdir -p .hidden dir/sub/deep && touch .secret top.txt")
            .await,
    );
    let out = h
        .edit(json!({"command": "view", "path": "/workspace"}))
        .await;
    assert_ok(&out);
    assert!(out.content.contains("/workspace/dir/\n"), "{}", out.content);
    assert!(out.content.contains("/workspace/dir/sub/\n"));
    assert!(out.content.contains("/workspace/top.txt\n"));
    assert!(!out.content.contains("notes.txt"), "{}", out.content);
    assert!(!out.content.contains("/deep"), "{}", out.content);
    assert!(!out.content.contains(".hidden") && !out.content.contains(".secret"));
    h.stop().await;
}

#[tokio::test]
async fn editor_content_is_not_interpreted_by_the_shell() {
    let Some(h) = Harness::new() else { return };
    let path = "/workspace/we ird $(touch pwned) 'q\".txt";
    let text = "$(touch pwned2) `touch pwned3` \\n ${HOME}\n";
    assert_ok(
        &h.edit(json!({"command": "create", "path": path, "file_text": text}))
            .await,
    );
    let out = h.edit(json!({"command": "view", "path": path})).await;
    assert!(out.content.contains(text.trim_end()), "{}", out.content);
    let out = h.bash("ls -A /workspace").await;
    assert!(!out.content.contains("pwned\n"), "{}", out.content);
    assert!(!out.content.contains("pwned2") && !out.content.contains("pwned3"));
    h.stop().await;
}

#[tokio::test]
async fn editor_str_replace_errors_are_fed_back() {
    let Some(h) = Harness::new() else { return };
    let path = "/workspace/dup.txt";
    assert_ok(
        &h.edit(json!({"command": "create", "path": path, "file_text": "x\ny\nx\n"}))
            .await,
    );
    let out = h
        .edit(json!({"command": "str_replace", "path": path, "old_str": "x", "new_str": "z"}))
        .await;
    assert_err(&out, "occurs 2 times");
    let out = h
        .edit(json!({"command": "str_replace", "path": path, "old_str": "nope", "new_str": "z"}))
        .await;
    assert_err(&out, "did not appear");
    let out = h
        .edit(json!({"command": "insert", "path": path, "insert_line": 9, "insert_text": "z"}))
        .await;
    assert_err(&out, "has 3 lines");
    assert_eq!(
        std::fs::read_to_string(h.agent.workspace_dir.join("dup.txt")).unwrap(),
        "x\ny\nx\n"
    );
    let out = h
        .edit(json!({"command": "view", "path": "/workspace/missing.txt"}))
        .await;
    assert_err(&out, "does not exist");
    let out = h
        .edit(json!({"command": "str_replace", "path": "/workspace", "old_str": "a"}))
        .await;
    assert_err(&out, "is a directory");
    h.stop().await;
}

#[tokio::test]
async fn editor_rejects_paths_outside_workspace() {
    let Some(h) = Harness::new() else { return };
    // Lexical rejections never start the container.
    for (path, needle) in [
        ("notes.txt", "absolute"),
        ("../etc/passwd", "absolute"),
        ("/etc/passwd", "outside"),
        ("/workspace/../etc/passwd", "outside"),
    ] {
        let out = h.edit(json!({"command": "view", "path": path})).await;
        assert_err(&out, needle);
        let out = h
            .edit(json!({"command": "create", "path": path, "file_text": "x"}))
            .await;
        assert_err(&out, needle);
    }
    assert!(!h.lazy().started());

    // Symlinks resolving outside /workspace are rejected inside the container.
    assert_ok(&h.bash("ln -s /etc /workspace/etc-link && ln -s /etc/passwd /workspace/pw && ln -s /tmp/x /workspace/dangling").await);
    for input in [
        json!({"command": "view", "path": "/workspace/pw"}),
        json!({"command": "view", "path": "/workspace/etc-link"}),
        json!({"command": "view", "path": "/workspace/etc-link/hostname"}),
        json!({"command": "create", "path": "/workspace/etc-link/evil", "file_text": "x"}),
        json!({"command": "create", "path": "/workspace/pw", "file_text": "x"}),
        json!({"command": "create", "path": "/workspace/dangling", "file_text": "x"}),
        json!({"command": "str_replace", "path": "/workspace/pw", "old_str": "root", "new_str": "x"}),
        json!({"command": "insert", "path": "/workspace/pw", "insert_line": 0, "insert_text": "x"}),
    ] {
        let out = h.edit(input.clone()).await;
        assert_err(&out, "outside /workspace");
    }
    assert_eq!(
        h.bash("test -e /tmp/x && echo exists || echo absent").await,
        ToolOutput::ok("absent\n")
    );
    // A symlink that stays inside the workspace is fine.
    assert_ok(
        &h.bash("mkdir real && ln -s /workspace/real /workspace/inside")
            .await,
    );
    assert_ok(
        &h.edit(json!({"command": "create", "path": "/workspace/inside/f", "file_text": "ok"}))
            .await,
    );
    assert_eq!(
        std::fs::read_to_string(h.agent.workspace_dir.join("real/f")).unwrap(),
        "ok"
    );
    h.stop().await;
}

#[tokio::test]
async fn invalid_parameters_are_fed_back() {
    let Some(h) = Harness::new() else { return };
    for input in [
        json!({"command": "view"}),
        json!({"command": "frobnicate", "path": "/workspace/a"}),
        json!({"command": "create", "path": "/workspace/a"}),
        json!({"command": "insert", "path": "/workspace/a", "insert_line": "one", "insert_text": "x"}),
        json!({"command": "undo_edit", "path": "/workspace/a"}),
    ] {
        let out = h.edit(input.clone()).await;
        assert!(out.is_error, "{input}");
    }
    let out = h.call(&BashTool, json!({"cmd": "ls"})).await;
    assert_err(&out, "command");
    // The model can retry with valid parameters in the same run.
    assert_ok(
        &h.edit(json!({"command": "create", "path": "/workspace/a", "file_text": "x"}))
            .await,
    );
    h.stop().await;
}

// ------------------------------------------------------------ lifecycle

#[tokio::test]
async fn container_starts_on_first_sandbox_tool_use_only() {
    let Some(h) = Harness::new() else { return };
    // Calls that fail validation or need no sandbox start nothing.
    let out = h.call(&BashTool, json!({"restart": true})).await;
    assert_ok(&out);
    assert_err(&h.call(&BashTool, json!({})).await, "command");
    assert_err(
        &h.edit(json!({"command": "view", "path": "relative"})).await,
        "absolute",
    );
    assert!(!h.lazy().started());
    assert!(h.containers().is_empty());

    for tool in sandbox_tools() {
        assert!(tool.uses_sandbox());
    }
    assert_ok(
        &h.edit(json!({"command": "view", "path": "/workspace"}))
            .await,
    );
    assert!(h.lazy().started());
    assert_eq!(h.containers().len(), 1);
    assert_ok(&h.bash("true").await);
    assert_eq!(h.containers().len(), 1, "one container per run");

    let names: Vec<String> = h.containers();
    h.stop().await;
    for id in names {
        let gone = !Command::new("docker")
            .args(["inspect", &id])
            .output()
            .unwrap()
            .status
            .success();
        assert!(gone, "container {id} not removed");
    }
}

#[tokio::test]
async fn sandbox_start_failure_is_fatal() {
    if !docker_available() {
        eprintln!("skipping: Docker is not available");
        return;
    }
    let data_dir = tempfile::tempdir().unwrap();
    let prefix = format!("tl{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
    let mut config = SandboxConfig::new("agents-tools:does-not-exist", data_dir.path());
    config.runtime = agents_sandbox::test_runtime();
    config.network = format!("agents-tl-{prefix}");
    config.instance = prefix;
    let network = config.network.clone();
    let sandbox = Arc::new(DockerToolSandbox::connect(config).unwrap());
    let mut agent = agent_spec("tl-missing-image");
    agent.workspace_dir = data_dir.path().join("ws");
    let lazy = LazySandbox::new(
        sandbox,
        agent.clone(),
        RunId::new(),
        DEFAULT_TOOL_EXEC_TIMEOUT,
    );
    let ctx = ToolContext {
        agent: &agent,
        run_id: RunId::new(),
        conversation_id: None,
        sandbox: &lazy,
        max_result_bytes: MAX_RESULT_BYTES,
    };
    let res = BashTool.call(&ctx, json!({"command": "ls"})).await;
    assert!(matches!(res, Err(ToolFatal::Sandbox(_))), "{res:?}");
    let res = TextEditorTool
        .call(&ctx, json!({"command": "view", "path": "/workspace"}))
        .await;
    assert!(matches!(res, Err(ToolFatal::Sandbox(_))));
    lazy.stop().await.unwrap();
    let _ = Command::new("docker")
        .args(["network", "rm", &network])
        .output();
}

/// uid tool containers run as (gvisor-sandbox D3): the platform's own uid,
/// or the configured non-root default (1000) when the tests run as root.
fn expected_container_uid() -> u32 {
    let dir = tempfile::tempdir().unwrap();
    let id = agents_core::host_fs::process_identity(dir.path()).unwrap();
    if id.is_root() { 1000 } else { id.uid }
}
