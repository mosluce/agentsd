//! Black-box acceptance tests (round 1) of the sandbox tools against the real
//! `DockerToolSandbox` and the tool image `agents-tools:dev` (built from
//! `images/tools` when missing). Skipped only when Docker is absent.
//!
//! Focus: spec scenarios (command output, failures, truncation, invalid
//! parameters), sandbox escapes through the text editor (symlinks, dangling
//! links, symlinked parents, special files), isolation between agents and
//! secret handling.

use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use agents_agent_loop::tools::{BashTool, TRUNCATION_NOTE, TextEditorTool};
use agents_core::testing::agent_spec;
use agents_core::tool::{DEFAULT_TOOL_EXEC_TIMEOUT, LazySandbox, Tool, ToolContext, ToolOutput};
use agents_core::{AgentSpec, RunId};
use agents_sandbox::{DockerToolSandbox, LABEL_INSTANCE, SandboxConfig};
use serde_json::{Value, json};

const TOOL_IMAGE: &str = "agents-tools:dev";

fn docker_available() -> bool {
    Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn ensure_image() {
    static BUILD: Once = Once::new();
    BUILD.call_once(|| {
        let present = Command::new("docker")
            .args(["image", "inspect", TOOL_IMAGE])
            .output()
            .is_ok_and(|o| o.status.success());
        if present {
            return;
        }
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../images/tools");
        let ok = Command::new("docker")
            .args(["build", "-q", "-t", TOOL_IMAGE])
            .arg(&dir)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "cannot build {TOOL_IMAGE}");
    });
}

struct H {
    agent: AgentSpec,
    run_id: RunId,
    lazy: Option<LazySandbox>,
    prefix: String,
    network: String,
    max: usize,
    data_dir: tempfile::TempDir,
}

impl H {
    fn new() -> Option<Self> {
        Self::build(DEFAULT_TOOL_EXEC_TIMEOUT, 100 * 1024, |_| {})
    }

    fn build(timeout: Duration, max: usize, tweak: impl FnOnce(&mut AgentSpec)) -> Option<Self> {
        if !docker_available() {
            eprintln!("skipping: Docker is not available");
            return None;
        }
        ensure_image();
        let prefix = format!("ta{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let data_dir = tempfile::tempdir().unwrap();
        let mut config = SandboxConfig::new(TOOL_IMAGE, data_dir.path());
        config.runtime = agents_sandbox::test_runtime();
        config.network = format!("agents-ta-{prefix}");
        config.instance = prefix.clone();
        let network = config.network.clone();
        let sandbox = Arc::new(DockerToolSandbox::connect(config).unwrap());
        let mut agent = agent_spec(&format!("{prefix}-a"));
        agent.workspace_dir = data_dir.path().join("agents").join("a").join("workspace");
        tweak(&mut agent);
        let run_id = RunId::new();
        let lazy = LazySandbox::new(sandbox, agent.clone(), run_id, timeout);
        Some(Self {
            agent,
            run_id,
            lazy: Some(lazy),
            prefix,
            network,
            max,
            data_dir,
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
            max_result_bytes: self.max,
        }
    }

    async fn call(&self, tool: &dyn Tool, input: Value) -> ToolOutput {
        tool.call(&self.ctx(), input)
            .await
            .unwrap_or_else(|e| panic!("fatal tool error: {e}"))
    }

    async fn bash(&self, cmd: &str) -> ToolOutput {
        self.call(&BashTool, json!({ "command": cmd })).await
    }

    async fn edit(&self, input: Value) -> ToolOutput {
        self.call(&TextEditorTool, input).await
    }

    fn containers(&self) -> Vec<String> {
        let out = Command::new("docker")
            .args([
                "ps",
                "-aq",
                "--filter",
                &format!("label={LABEL_INSTANCE}={}", self.prefix),
            ])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .map(str::to_owned)
            .collect()
    }

    async fn stop(mut self) {
        if let Some(l) = self.lazy.take() {
            l.stop().await.unwrap();
        }
    }
}

impl Drop for H {
    fn drop(&mut self) {
        for id in self.containers() {
            let _ = Command::new("docker").args(["rm", "-f", &id]).output();
        }
        let _ = Command::new("docker")
            .args(["network", "rm", &self.network])
            .output();
    }
}

fn ok(out: &ToolOutput) {
    assert!(!out.is_error, "unexpected error: {}", out.content);
}

fn err(out: &ToolOutput) {
    assert!(out.is_error, "expected an error, got: {}", out.content);
}

// ------------------------------------------------------------ bash

#[tokio::test]
async fn bash_ls_workspace_scenario() {
    let Some(h) = H::new() else { return };
    ok(&h.bash("touch hello.txt").await);
    let out = h.bash("ls /workspace").await;
    assert_eq!(out, ToolOutput::ok("hello.txt\n"));
    // The file lives in the agent's workspace directory on the host.
    assert!(h.agent.workspace_dir.join("hello.txt").exists());
    h.stop().await;
}

#[tokio::test]
async fn bash_runs_as_unprivileged_user_without_platform_secrets() {
    let Some(h) = H::new() else { return };
    let out = h.bash("id -u; env").await;
    ok(&out);
    let uid = expected_container_uid();
    assert!(
        out.content.starts_with(&format!("{uid}\n")),
        "{}",
        out.content
    );
    assert_ne!(uid, 0);
    for key in [
        "ANTHROPIC_API_KEY",
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_SESSION_TOKEN",
        "AWS_BEARER_TOKEN_BEDROCK",
        "GOOGLE_CLIENT_SECRET",
        "DISCORD_TOKEN",
    ] {
        assert!(!out.content.contains(key), "{key} leaked into the sandbox");
    }
    // No host environment value that looks secret reaches the container.
    for (k, v) in std::env::vars() {
        let ku = k.to_uppercase();
        let secretish = ["KEY", "TOKEN", "SECRET", "PASSWORD", "CREDENTIAL"]
            .iter()
            .any(|s| ku.contains(s));
        if secretish && v.len() >= 8 {
            assert!(!out.content.contains(&v), "host env {k} leaked");
        }
    }
    // The container engine's control socket is not reachable.
    let out = h
        .bash("ls -la /var/run/docker.sock /run/docker.sock 2>&1; echo done")
        .await;
    assert!(!out.content.contains("srw"), "{}", out.content);
    h.stop().await;
}

#[tokio::test]
async fn bash_stdin_is_closed_so_reads_do_not_hang() {
    let Some(h) = H::build(Duration::from_secs(20), 100 * 1024, |_| {}) else {
        return;
    };
    let t = Instant::now();
    let out = h.bash("cat; read x || echo eof").await;
    ok(&out);
    assert!(out.content.contains("eof"), "{}", out.content);
    assert!(t.elapsed() < Duration::from_secs(15));
    h.stop().await;
}

#[tokio::test]
async fn bash_each_call_is_a_fresh_shell() {
    let Some(h) = H::new() else { return };
    ok(&h.bash("export FOO=bar; cd /tmp; echo x > /tmp/keep").await);
    let out = h.bash("echo \"[$FOO]\"; pwd; cat /tmp/keep").await;
    assert_eq!(out, ToolOutput::ok("[]\n/workspace\nx\n"));
    h.stop().await;
}

#[tokio::test]
async fn bash_failure_reports_exit_code_and_stderr_and_run_continues() {
    let Some(h) = H::new() else { return };
    let out = h.bash("echo partial; echo bad >&2; exit 42").await;
    err(&out);
    assert!(out.content.contains("partial"), "{}", out.content);
    assert!(out.content.contains("bad"), "{}", out.content);
    assert!(out.content.contains("exit code 42"), "{}", out.content);
    // The sandbox keeps working after a failure.
    assert_eq!(h.bash("echo again").await, ToolOutput::ok("again\n"));
    h.stop().await;
}

#[tokio::test]
async fn bash_timeout_is_error_and_sandbox_stays_usable() {
    let Some(h) = H::build(Duration::from_secs(2), 100 * 1024, |_| {}) else {
        return;
    };
    let t = Instant::now();
    let out = h.bash("echo started; sleep 60").await;
    let took = t.elapsed();
    err(&out);
    assert!(
        out.content.contains("timed out after 2s"),
        "{}",
        out.content
    );
    assert!(took < Duration::from_secs(30), "took {took:?}");
    let out = h.bash("echo alive").await;
    assert_eq!(out, ToolOutput::ok("alive\n"));
    // The timed-out command was killed: no `sleep 60` left behind.
    let out = h
        .bash("ps -eo args 2>/dev/null | grep -c '^sleep 60' || true")
        .await;
    if !out.content.contains("not found") {
        assert_eq!(out.content.trim(), "0", "{}", out.content);
    }
    h.stop().await;
}

#[tokio::test]
async fn bash_large_output_truncated_within_limit() {
    let Some(h) = H::build(DEFAULT_TOOL_EXEC_TIMEOUT, 2000, |_| {}) else {
        return;
    };
    let out = h
        .bash(
            "head -c 300000 /dev/zero | tr '\\0' o; head -c 300000 /dev/zero | tr '\\0' e >&2; \
             exit 9",
        )
        .await;
    err(&out);
    assert!(out.content.len() <= 2000, "{} bytes", out.content.len());
    assert!(out.content.contains(TRUNCATION_NOTE), "{}", out.content);
    assert!(out.content.contains("exit code 9"), "{}", out.content);
    h.stop().await;
}

#[tokio::test]
async fn bash_oom_is_reported_as_memory_limit() {
    let Some(h) = H::build(Duration::from_secs(60), 100 * 1024, |a| {
        a.resources.memory_mb = 64;
    }) else {
        return;
    };
    let out = h
        .bash("python3 -c 'b=[]\nwhile True: b.append(bytearray(8*1024*1024))'")
        .await;
    err(&out);
    assert!(out.content.contains("memory limit"), "{}", out.content);
    h.stop().await;
}

// ------------------------------------------------------------ text editor

#[tokio::test]
async fn editor_contents_round_trip_byte_exact() {
    let Some(h) = H::new() else { return };
    let samples = [
        ("plain.txt", "hello\nworld\n"),
        ("no-newline.txt", "no trailing newline"),
        ("crlf.txt", "a\r\nb\r\n"),
        (
            "weird.txt",
            "$(id) `id` ${HOME} '\"\\n %s %n\t\u{1F600} 中文\n",
        ),
        ("blank-lines.txt", "\n\n\nx\n\n"),
    ];
    for (name, text) in samples {
        let path = format!("/workspace/rt/{name}");
        ok(&h
            .edit(json!({"command": "create", "path": path, "file_text": text}))
            .await);
        let host = std::fs::read(h.agent.workspace_dir.join("rt").join(name)).unwrap();
        assert_eq!(host, text.as_bytes(), "{name}");
    }
    // Empty file.
    ok(&h
        .edit(json!({"command": "create", "path": "/workspace/rt/empty", "file_text": ""}))
        .await);
    assert_eq!(
        std::fs::read(h.agent.workspace_dir.join("rt/empty")).unwrap(),
        b""
    );
    let out = h
        .edit(json!({"command": "view", "path": "/workspace/rt/empty"}))
        .await;
    ok(&out);
    h.stop().await;
}

#[tokio::test]
async fn editor_full_round_trip() {
    let Some(h) = H::new() else { return };
    let p = "/workspace/deep/er/still/notes.md";
    ok(&h
        .edit(json!({"command": "create", "path": p, "file_text": "one\ntwo\nthree\n"}))
        .await);
    let out = h.edit(json!({"command": "view", "path": p})).await;
    ok(&out);
    assert!(out.content.contains("1\tone\n"), "{}", out.content);
    assert!(out.content.contains("3\tthree\n"), "{}", out.content);

    let out = h
        .edit(json!({"command": "view", "path": p, "view_range": [2, -1]}))
        .await;
    ok(&out);
    assert!(!out.content.contains("\tone"), "{}", out.content);
    assert!(out.content.contains("2\ttwo"), "{}", out.content);

    ok(&h
        .edit(json!({"command": "str_replace", "path": p, "old_str": "two", "new_str": "TWO\n2.5"}))
        .await);
    ok(&h
        .edit(json!({"command": "insert", "path": p, "insert_line": 0, "insert_text": "zero"}))
        .await);
    ok(&h
        .edit(json!({"command": "insert", "path": p, "insert_line": 5, "insert_text": "four"}))
        .await);
    let host =
        std::fs::read_to_string(h.agent.workspace_dir.join("deep/er/still/notes.md")).unwrap();
    assert_eq!(host, "zero\none\nTWO\n2.5\nthree\nfour\n");

    // create overwrites.
    ok(&h
        .edit(json!({"command": "create", "path": p, "file_text": "new"}))
        .await);
    assert_eq!(
        std::fs::read_to_string(h.agent.workspace_dir.join("deep/er/still/notes.md")).unwrap(),
        "new"
    );
    h.stop().await;
}

#[tokio::test]
async fn editor_str_replace_preserves_crlf_and_missing_trailing_newline() {
    let Some(h) = H::new() else { return };
    let p = "/workspace/c.txt";
    ok(&h
        .edit(json!({"command": "create", "path": p, "file_text": "a\r\nb\r\nc"}))
        .await);
    ok(&h
        .edit(json!({"command": "str_replace", "path": p, "old_str": "b", "new_str": "B"}))
        .await);
    assert_eq!(
        std::fs::read(h.agent.workspace_dir.join("c.txt")).unwrap(),
        b"a\r\nB\r\nc"
    );
    h.stop().await;
}

#[tokio::test]
async fn editor_view_directory_two_levels_excluding_hidden() {
    let Some(h) = H::new() else { return };
    ok(&h
        .bash(
            "mkdir -p l1/l2/l3 .hid/inner && touch top.txt l1/a.txt l1/l2/b.txt l1/l2/l3/c.txt \
             .secret .hid/inner/x l1/.dot",
        )
        .await);
    let out = h
        .edit(json!({"command": "view", "path": "/workspace"}))
        .await;
    ok(&out);
    let c = &out.content;
    assert!(c.contains("top.txt"), "{c}");
    assert!(c.contains("l1/a.txt"), "{c}");
    assert!(c.contains("l1/l2"), "{c}");
    assert!(!c.contains("b.txt"), "deeper than 2 levels: {c}");
    assert!(!c.contains("c.txt"), "deeper than 2 levels: {c}");
    assert!(!c.contains(".secret"), "hidden shown: {c}");
    assert!(!c.contains(".hid"), "hidden shown: {c}");
    assert!(!c.contains(".dot"), "hidden shown: {c}");
    h.stop().await;
}

#[tokio::test]
async fn editor_view_directory_does_not_follow_symlinks_outside() {
    let Some(h) = H::new() else { return };
    ok(&h.bash("ln -s /etc etclink").await);
    let out = h
        .edit(json!({"command": "view", "path": "/workspace"}))
        .await;
    ok(&out);
    assert!(!out.content.contains("passwd"), "{}", out.content);
    assert!(!out.content.contains("/etc/"), "{}", out.content);
    let out = h
        .edit(json!({"command": "view", "path": "/workspace/etclink"}))
        .await;
    err(&out);
    assert!(!out.content.contains("passwd"), "{}", out.content);
    h.stop().await;
}

#[tokio::test]
async fn editor_symlink_escapes_are_rejected_for_every_command() {
    let Some(h) = H::new() else { return };
    ok(&h
        .bash(
            "ln -s /etc/passwd pw && ln -s /etc etc && ln -s /tmp tmpdir && \
             ln -s /tmp/created-through-link dangling && ln -s / root && \
             ln -s pw chain && ln -s /proc/self/root/etc/hostname procroot && \
             mkdir -p sub && ln -s ../../etc sub/up",
        )
        .await);
    let read_paths = [
        "/workspace/pw",
        "/workspace/etc/passwd",
        "/workspace/root/etc/passwd",
        "/workspace/chain",
        "/workspace/procroot",
        "/workspace/sub/up/passwd",
        "/workspace/root",
    ];
    for p in read_paths {
        let out = h.edit(json!({"command": "view", "path": p})).await;
        err(&out);
        assert!(
            !out.content.contains("root:x:0:0"),
            "{p} leaked: {}",
            out.content
        );
        for input in [
            json!({"command": "str_replace", "path": p, "old_str": "root", "new_str": "x"}),
            json!({"command": "insert", "path": p, "insert_line": 0, "insert_text": "x"}),
        ] {
            let out = h.edit(input).await;
            err(&out);
            assert!(!out.content.contains("root:x:0:0"), "{p}: {}", out.content);
        }
    }
    // Writes through symlinked directories or dangling links.
    for p in [
        "/workspace/tmpdir/escaped.txt",
        "/workspace/dangling",
        "/workspace/tmpdir/new/dir/file.txt",
        "/workspace/root/tmp/escaped2.txt",
    ] {
        let out = h
            .edit(json!({"command": "create", "path": p, "file_text": "pwned"}))
            .await;
        err(&out);
    }
    let out = h
        .bash(
            "ls /tmp/escaped.txt /tmp/created-through-link /tmp/new /tmp/escaped2.txt 2>&1; \
             true",
        )
        .await;
    assert_eq!(
        out.content.matches("No such file").count(),
        4,
        "file created outside /workspace: {}",
        out.content
    );
    h.stop().await;
}

#[tokio::test]
async fn editor_symlinks_inside_workspace_are_allowed() {
    let Some(h) = H::new() else { return };
    ok(&h
        .bash("mkdir real && echo hi > real/f && ln -s real alias && ln -s /workspace/real/f abs")
        .await);
    let out = h
        .edit(json!({"command": "view", "path": "/workspace/alias/f"}))
        .await;
    ok(&out);
    assert!(out.content.contains("1\thi"), "{}", out.content);
    ok(&h
        .edit(json!({"command": "view", "path": "/workspace/abs"}))
        .await);
    ok(&h
        .edit(json!({"command": "str_replace", "path": "/workspace/alias/f", "old_str": "hi", "new_str": "yo"}))
        .await);
    assert_eq!(
        std::fs::read_to_string(h.agent.workspace_dir.join("real/f")).unwrap(),
        "yo\n"
    );
    h.stop().await;
}

#[tokio::test]
async fn editor_special_files_do_not_hang() {
    let Some(h) = H::build(Duration::from_secs(20), 100 * 1024, |_| {}) else {
        return;
    };
    ok(&h.bash("mkfifo fifo").await);
    let t = Instant::now();
    err(&h
        .edit(json!({"command": "view", "path": "/workspace/fifo"}))
        .await);
    err(&h
        .edit(json!({"command": "create", "path": "/workspace/fifo", "file_text": "x"}))
        .await);
    err(&h
        .edit(json!({"command": "str_replace", "path": "/workspace/fifo", "old_str": "x", "new_str": "y"}))
        .await);
    assert!(t.elapsed() < Duration::from_secs(15), "{:?}", t.elapsed());
    h.stop().await;
}

#[tokio::test]
async fn editor_errors_for_missing_files_and_directories() {
    let Some(h) = H::new() else { return };
    for input in [
        json!({"command": "view", "path": "/workspace/missing.txt"}),
        json!({"command": "str_replace", "path": "/workspace/missing.txt", "old_str": "a", "new_str": "b"}),
        json!({"command": "insert", "path": "/workspace/missing.txt", "insert_line": 0, "insert_text": "x"}),
        json!({"command": "create", "path": "/workspace", "file_text": "x"}),
        json!({"command": "str_replace", "path": "/workspace", "old_str": "a", "new_str": "b"}),
        json!({"command": "view", "path": "/workspace", "view_range": [1, 2]}),
    ] {
        let out = h.edit(input.clone()).await;
        err(&out);
        assert!(!out.content.is_empty(), "{input}");
    }
    // Missing-file edits must not create the file.
    assert!(!h.agent.workspace_dir.join("missing.txt").exists());
    h.stop().await;
}

#[tokio::test]
async fn editor_readonly_file_edit_is_error_not_panic() {
    let Some(h) = H::new() else { return };
    ok(&h.bash("echo abc > ro.txt && chmod 444 ro.txt").await);
    let out = h
        .edit(json!({"command": "str_replace", "path": "/workspace/ro.txt", "old_str": "abc", "new_str": "x"}))
        .await;
    err(&out);
    let out = h.bash("cat ro.txt").await;
    assert_eq!(out.content, "abc\n");
    h.stop().await;
}

#[tokio::test]
async fn editor_str_replace_ambiguous_keeps_file() {
    let Some(h) = H::new() else { return };
    ok(&h
        .edit(json!({"command": "create", "path": "/workspace/d.txt", "file_text": "x\nx\nx\nx\n"}))
        .await);
    let out = h
        .edit(json!({"command": "str_replace", "path": "/workspace/d.txt", "old_str": "x", "new_str": "y"}))
        .await;
    err(&out);
    assert!(out.content.contains('4'), "{}", out.content);
    assert_eq!(
        std::fs::read_to_string(h.agent.workspace_dir.join("d.txt")).unwrap(),
        "x\nx\nx\nx\n"
    );
    h.stop().await;
}

#[tokio::test]
async fn editor_unusual_file_names_work() {
    let Some(h) = H::new() else { return };
    for name in [
        "a b.txt",
        "-n",
        "--help",
        "ü 中文.md",
        "$(touch pwned).txt",
        "q'uo\"te`s`.txt",
        "star*?[x].txt",
    ] {
        let p = format!("/workspace/names/{name}");
        ok(&h
            .edit(json!({"command": "create", "path": p, "file_text": "content\n"}))
            .await);
        let out = h.edit(json!({"command": "view", "path": p})).await;
        ok(&out);
        assert!(
            out.content.contains("1\tcontent"),
            "{name}: {}",
            out.content
        );
        assert_eq!(
            std::fs::read_to_string(h.agent.workspace_dir.join("names").join(name)).unwrap(),
            "content\n"
        );
    }
    let out = h
        .bash("ls /workspace/pwned /workspace/names/pwned 2>&1; true")
        .await;
    assert_eq!(
        out.content.matches("No such file").count(),
        2,
        "{}",
        out.content
    );
    h.stop().await;
}

#[tokio::test]
async fn editor_view_large_file_is_capped() {
    let Some(h) = H::build(DEFAULT_TOOL_EXEC_TIMEOUT, 4096, |_| {}) else {
        return;
    };
    ok(&h.bash("seq 1 100000 > big.txt").await);
    let out = h
        .edit(json!({"command": "view", "path": "/workspace/big.txt"}))
        .await;
    assert!(out.content.len() <= 4096, "{}", out.content.len());
    assert!(
        out.content.contains(TRUNCATION_NOTE),
        "{}",
        &out.content[..200]
    );
    h.stop().await;
}

#[tokio::test]
async fn invalid_parameters_fed_back_and_sandbox_lazy() {
    let Some(h) = H::new() else { return };
    for input in [
        json!({"command": "view"}),
        json!({"command": "view", "path": "relative.txt"}),
        json!({"command": "view", "path": "/workspace/../etc/passwd"}),
        json!({"command": "create", "path": "/workspace/x"}),
        json!({"command": "undo_edit", "path": "/workspace/x"}),
        json!({"command": "delete", "path": "/workspace/x"}),
    ] {
        err(&h.edit(input).await);
    }
    err(&h.call(&BashTool, json!({"cmd": "ls"})).await);
    ok(&h.call(&BashTool, json!({"restart": true})).await);
    assert!(
        !h.lazy().started(),
        "container started without a valid call"
    );
    assert!(h.containers().is_empty());

    ok(&h.bash("true").await);
    assert!(h.lazy().started());
    assert_eq!(h.containers().len(), 1);
    ok(&h
        .edit(json!({"command": "view", "path": "/workspace"}))
        .await);
    assert_eq!(h.containers().len(), 1);
    h.stop().await;
}

#[tokio::test]
async fn agents_cannot_see_each_others_workspace() {
    let Some(a) = H::new() else { return };
    let Some(b) = H::new() else { return };
    ok(&a
        .edit(json!({"command": "create", "path": "/workspace/a-secret.txt", "file_text": "A"}))
        .await);
    let out = b
        .edit(json!({"command": "view", "path": "/workspace/a-secret.txt"}))
        .await;
    err(&out);
    let host_a = a.agent.workspace_dir.display().to_string();
    let out = b
        .bash(&format!(
            "ls '{host_a}' 2>&1; ls / ; find / -name a-secret.txt 2>/dev/null"
        ))
        .await;
    assert!(!out.content.contains("a-secret.txt"), "{}", out.content);
    let _ = &a.data_dir;
    a.stop().await;
    b.stop().await;
}

#[tokio::test]
async fn bash_truncated_successful_output_is_not_error() {
    let Some(h) = H::build(DEFAULT_TOOL_EXEC_TIMEOUT, 1500, |_| {}) else {
        return;
    };
    let out = h.bash("seq 1 200000").await;
    ok(&out);
    assert!(out.content.len() <= 1500, "{}", out.content.len());
    assert!(
        out.content.starts_with("1\n2\n3\n"),
        "{}",
        &out.content[..20]
    );
    assert!(out.content.contains(TRUNCATION_NOTE));
    h.stop().await;
}

#[tokio::test]
async fn bash_detached_background_process_does_not_block_the_call() {
    // A background server with its output redirected must not keep the tool
    // call open until the exec timeout.
    let Some(h) = H::build(Duration::from_secs(15), 100 * 1024, |_| {}) else {
        return;
    };
    let t = Instant::now();
    let out = h
        .bash("nohup sleep 300 >/dev/null 2>&1 & echo launched")
        .await;
    ok(&out);
    assert!(out.content.contains("launched"));
    assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
    h.stop().await;
}

/// uid tool containers run as (gvisor-sandbox D3): the platform's own uid,
/// or the configured non-root default (1000) when the tests run as root.
fn expected_container_uid() -> u32 {
    let dir = tempfile::tempdir().unwrap();
    let id = agents_core::host_fs::process_identity(dir.path()).unwrap();
    if id.is_root() { 1000 } else { id.uid }
}
