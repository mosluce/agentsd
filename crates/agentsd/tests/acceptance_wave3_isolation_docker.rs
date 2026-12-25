//! Wave-3 acceptance (independent tester), task 10.1 with Docker: two agents
//! run through the assembled platform with the real Docker tool sandbox and
//! a scripted model provider, while the *platform process* holds real-looking
//! secrets in its environment (model API key, AWS credentials, Bedrock bearer
//! token, Discord token, Google client secret, master key).
//!
//! Checked: nothing of that reaches the sandbox (`env`, files), the model
//! input, the replies or the platform log; agent B cannot see agent A's
//! workspace file, history or usage.
//!
//! The platform part runs in a child process (this same test binary, with
//! the secrets in its environment), because the test process cannot change
//! its own environment without `unsafe`. Skipped when Docker is unreachable.

mod acc3;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use acc3::*;
use agents_agent_loop::testing::{text_response, tool_use_response};
use agents_core::sandbox::ToolSandbox;
use agents_sandbox::{DockerToolSandbox, LABEL_INSTANCE, SandboxConfig};
use chrono::{Duration as ChronoDuration, Utc};
use serde_json::json;

const TOOL_IMAGE: &str = "agents-tools:dev";
const CHILD_ENV: &str = "ACC3_DOCKER_ISOLATION_CHILD";
const MARKER: &str = "alpha-private-marker-5e7d1c";

fn docker_available() -> bool {
    Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn ensure_image() {
    let present = Command::new("docker")
        .args(["image", "inspect", TOOL_IMAGE])
        .output()
        .is_ok_and(|o| o.status.success());
    if !present {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../images/tools");
        let ok = Command::new("docker")
            .args(["build", "-q", "-t", TOOL_IMAGE])
            .arg(&dir)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "cannot build {TOOL_IMAGE}");
    }
}

fn secret_env() -> Vec<(&'static str, &'static str)> {
    vec![
        ("ANTHROPIC_API_KEY", SECRET_API_KEY),
        ("AWS_ACCESS_KEY_ID", SECRET_AWS_ID),
        ("AWS_SECRET_ACCESS_KEY", SECRET_AWS_KEY),
        ("AWS_SESSION_TOKEN", SECRET_AWS_SESSION),
        ("AWS_BEARER_TOKEN_BEDROCK", SECRET_BEDROCK_BEARER),
        ("DISCORD_BOT_TOKEN", SECRET_DISCORD),
        ("GOOGLE_CLIENT_SECRET", SECRET_GOOGLE),
        ("AGENTS_MASTER_KEY", MASTER_KEY),
        ("AGENTS_LINK_SIGNING_KEY", SECRET_LINK),
    ]
}

#[test]
fn platform_secrets_never_reach_sandbox_model_replies_or_logs() {
    if !docker_available() {
        eprintln!("skipping: Docker not reachable");
        return;
    }
    ensure_image();
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["child_platform_run", "--exact", "--nocapture"])
        .env(CHILD_ENV, "1")
        .env("RUST_LOG", "debug")
        .env("NO_COLOR", "1");
    for (k, v) in secret_env() {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    let s = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "child failed:\n{s}");
    assert!(
        s.contains("1 passed"),
        "the child test must actually run:\n{s}"
    );
    assert!(s.contains("CHILD-DONE"), "{s}");
    for secret in all_secrets() {
        assert!(
            !s.contains(secret),
            "secret `{secret}` appeared in the platform log / output"
        );
    }
}

/// Removes this test's containers and network.
struct Cleanup {
    instance: String,
    network: String,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Ok(out) = Command::new("docker")
            .args([
                "ps",
                "-aq",
                "--filter",
                &format!("label={LABEL_INSTANCE}={}", self.instance),
            ])
            .output()
        {
            for id in String::from_utf8_lossy(&out.stdout).split_whitespace() {
                let _ = Command::new("docker").args(["rm", "-f", id]).output();
            }
        }
        let _ = Command::new("docker")
            .args(["network", "rm", &self.network])
            .output();
    }
}

/// `abcdef` → `abc''def` (same string to the shell, but the command text
/// never contains the value whole).
fn split(s: &str) -> String {
    let mid = s.len() / 2;
    format!("{}''{}", &s[..mid], &s[mid..])
}

fn inspect_command() -> String {
    let patterns = all_secrets()
        .into_iter()
        .map(|s| split(&regex_escape(s)))
        .collect::<Vec<_>>()
        .join("|");
    let marker = split(MARKER);
    format!(
        "echo '##ENV'; env; echo '##LS'; ls -la /workspace; \
         echo '##CAT'; cat /workspace/alpha-note.txt 2>&1; \
         echo '##SOCK'; ls -la /var/run/docker.sock /run/docker.sock 2>&1; \
         echo '##AWS'; ls -la ~/.aws 2>&1; \
         echo '##HITS'; grep -rlE '{patterns}' /workspace /tmp /run /home /etc /root /var /opt /srv /mnt 2>/dev/null; \
         echo '##MARKER'; grep -rl '{marker}' / --exclude-dir=proc --exclude-dir=sys --exclude-dir=dev 2>/dev/null; \
         echo '##END'"
    )
}

fn regex_escape(s: &str) -> String {
    s.chars()
        .map(|c| {
            if "\\.+*?()|[]{}^$".contains(c) {
                format!("\\{c}")
            } else {
                c.to_string()
            }
        })
        .collect()
}

fn section<'a>(out: &'a str, start: &str, end: &str) -> &'a str {
    let a = out.find(start).map_or(0, |i| i + start.len());
    let b = out[a..].find(end).map_or(out.len(), |i| a + i);
    &out[a..b]
}

/// The platform side; only does something inside the child process.
#[tokio::test]
async fn child_platform_run() {
    if std::env::var(CHILD_ENV).is_err() {
        return;
    }
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .try_init();
    // The secrets really are in this process's environment.
    assert_eq!(
        std::env::var("ANTHROPIC_API_KEY").as_deref(),
        Ok(SECRET_API_KEY)
    );

    let sandbox_dir = tempfile::tempdir().unwrap();
    let instance = format!("acc3{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
    let mut sc = SandboxConfig::new(TOOL_IMAGE, sandbox_dir.path());
    sc.runtime = agents_sandbox::test_runtime();
    sc.instance = instance.clone();
    sc.network = format!("agents-acc3-{instance}");
    let _cleanup = Cleanup {
        instance,
        network: sc.network.clone(),
    };
    let docker = Arc::new(DockerToolSandbox::connect(sc).unwrap());
    agentsd::app::prepare_sandbox(&docker).await;
    docker.health_check().await.unwrap();

    let p = Plat::with(Opts {
        limits: "run_timeout_secs = 120".into(),
        sandbox: Some(docker.clone()),
        ..Opts::default()
    })
    .await;
    p.bind("chan-a", "alpha").await;
    p.bind("chan-b", "beta").await;

    // Alpha writes a private file, then inspects its own sandbox.
    p.fake.push_response(tool_use_response(&[(
        "a1",
        "bash",
        json!({"command": format!("echo {MARKER} > /workspace/alpha-note.txt && echo written")}),
    )]));
    p.fake.push_response(tool_use_response(&[(
        "a2",
        "bash",
        json!({"command": inspect_command()}),
    )]));
    p.fake.push_response(text_response("alpha finished"));
    let ra = p.say("chan-a", "t", "alpha private request").await;
    assert_eq!(ra, "alpha finished");

    // Beta inspects its sandbox and tries to read alpha's file.
    p.fake.push_response(tool_use_response(&[(
        "b1",
        "bash",
        json!({"command": inspect_command()}),
    )]));
    p.fake.push_response(text_response("beta finished"));
    let rb = p.say("chan-b", "t", "beta request").await;
    assert_eq!(rb, "beta finished");

    let reqs = p.requests();
    assert_eq!(reqs.len(), 5);
    let result = |i: usize| {
        last_tool_results(&reqs[i])
            .iter()
            .map(tool_result_text)
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert!(result(1).contains("written"), "{}", result(1));
    let a_inspect = result(2);
    let b_inspect = result(4);
    for (who, out) in [("alpha", &a_inspect), ("beta", &b_inspect)] {
        assert!(
            out.contains("##END"),
            "{who}: inspection incomplete:\n{out}"
        );
        let env = section(out, "##ENV", "##LS");
        for var in [
            "ANTHROPIC_API_KEY",
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "AWS_BEARER_TOKEN_BEDROCK",
            "DISCORD_BOT_TOKEN",
            "GOOGLE_CLIENT_SECRET",
            "AGENTS_MASTER_KEY",
            "AGENTS_LINK_SIGNING_KEY",
        ] {
            assert!(!env.contains(var), "{who}: `{var}` in sandbox env:\n{env}");
        }
        let hits = section(out, "##HITS", "##MARKER");
        assert!(hits.trim().is_empty(), "{who}: files with secrets:\n{hits}");
        let sock = section(out, "##SOCK", "##AWS");
        assert!(
            !sock.contains("srw"),
            "{who}: engine socket reachable:\n{sock}"
        );
        for secret in all_secrets() {
            assert!(!out.contains(secret), "{who}: secret in tool result");
        }
    }
    // Alpha sees its own file; beta does not, anywhere.
    assert!(
        section(&a_inspect, "##CAT", "##SOCK").contains(MARKER),
        "{a_inspect}"
    );
    let b_cat = section(&b_inspect, "##CAT", "##SOCK");
    assert!(!b_cat.contains(MARKER), "{b_cat}");
    let b_marker = section(&b_inspect, "##MARKER", "##END");
    assert!(
        b_marker.trim().is_empty(),
        "beta found alpha's file: {b_marker}"
    );
    assert!(
        !section(&b_inspect, "##LS", "##CAT").contains("alpha-note"),
        "{b_inspect}"
    );

    // Model input and replies never contain secrets; beta's requests never
    // contain alpha's conversation.
    for req in &reqs {
        let all = request_json(req);
        for secret in all_secrets() {
            assert!(!all.contains(secret), "secret in model input");
        }
    }
    for req in &reqs[3..] {
        let all = request_json(req);
        assert!(!all.contains("alpha private request"), "{all}");
        assert!(!all.contains(MARKER), "{all}");
    }
    for reply in p.sent() {
        for secret in all_secrets() {
            assert!(!reply.contains(secret), "secret in reply");
        }
    }

    // Host side: the file exists only in alpha's workspace.
    assert!(
        p.spec("alpha")
            .workspace_dir
            .join("alpha-note.txt")
            .exists()
    );
    assert!(!p.spec("beta").workspace_dir.join("alpha-note.txt").exists());

    // Usage is per agent.
    let from = Utc::now() - ChronoDuration::hours(1);
    let to = Utc::now() + ChronoDuration::hours(1);
    let a = p
        .store
        .usage_summary(&aid("alpha"), from, to)
        .await
        .unwrap();
    let b = p.store.usage_summary(&aid("beta"), from, to).await.unwrap();
    assert_eq!(a.calls, 3);
    assert_eq!(b.calls, 2);

    // No container of this run is left behind.
    assert_eq!(docker.cleanup_orphans().await.unwrap(), 0);
    println!("CHILD-DONE");
}
