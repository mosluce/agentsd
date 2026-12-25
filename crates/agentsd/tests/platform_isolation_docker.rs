//! Task 10.1: two agents run through the full platform assembly (chat path →
//! runner → tool loop → real Docker tool sandbox, fake model provider). Their
//! histories, workspaces and usage are mutually invisible, and inside the
//! sandbox (`env` and the filesystem, inspected with the `bash` tool) there
//! is no model credential, AWS credential, Google token or Discord token.
//!
//! Requires Docker and the tool image `agents-tools:dev` (built from
//! `images/tools` when missing); skipped when Docker is not reachable.

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use agents_agent_loop::testing::{text_response, tool_use_response};
use agents_connector_gdrive::{Gdrive, GdriveSettings};
use agents_core::config::Secrets;
use agents_core::sandbox::ToolSandbox;
use agents_sandbox::{DockerToolSandbox, LABEL_INSTANCE, SandboxConfig};
use agents_store::{MasterKey, SecretString};
use chrono::{Duration as ChronoDuration, Utc};
use common::*;
use serde_json::json;

const TOOL_IMAGE: &str = "agents-tools:dev";
const MASTER_KEY: &str = "Q0NDQ0NDQ0NDQ0NDQ0NDQ0NDQ0NDQ0NDQ0NDQ0NDQ0M=";
const GOOGLE_REFRESH_TOKEN: &str = "1//SECRET-GOOGLE-REFRESH-TOKEN-a1b2c3";
const GOOGLE_CLIENT_SECRET: &str = "SECRET-GOOGLE-CLIENT-SECRET-d4e5";
const DISCORD_TOKEN: &str = "SECRET-DISCORD-TOKEN-f6g7";
const MARKER_A: &str = "workspace-marker-of-agent-a-7c1e";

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

/// Removes this test's containers and network.
struct Cleanup {
    instance: String,
    network: String,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let out = Command::new("docker")
            .args([
                "ps",
                "-aq",
                "--filter",
                &format!("label={LABEL_INSTANCE}={}", self.instance),
            ])
            .output();
        if let Ok(out) = out {
            for id in String::from_utf8_lossy(&out.stdout).split_whitespace() {
                let _ = Command::new("docker").args(["rm", "-f", id]).output();
            }
        }
        let _ = Command::new("docker")
            .args(["network", "rm", &self.network])
            .output();
    }
}

/// What a sandbox inspection prints: the environment, then every file under
/// the usual writable / mounted locations that contains a planted secret.
///
/// Searched values are split into two shell-quoted halves, so the command
/// (which the model "sent" and the history keeps) never contains them whole.
fn inspect_command() -> String {
    let secrets = [
        GOOGLE_REFRESH_TOKEN,
        GOOGLE_CLIENT_SECRET,
        DISCORD_TOKEN,
        MASTER_KEY,
    ]
    .map(split_quoted)
    .join("|");
    let marker = split_quoted(MARKER_A);
    format!(
        "echo '== env'; env; \
         echo '== ls'; ls -a / /workspace /run /tmp 2>&1; \
         echo '== hits'; grep -rlE '{secrets}' /workspace /tmp /run /home /etc /root /var 2>/dev/null; \
         echo '== aws'; ls -a ~/.aws /home/*/.aws 2>&1; \
         echo '== marker'; grep -rl '{marker}' / --exclude-dir=proc --exclude-dir=sys 2>/dev/null; \
         echo '== end'"
    )
}

#[tokio::test]
async fn two_agents_are_isolated_and_the_sandbox_holds_no_credentials() {
    if !docker_available() {
        eprintln!("skipping: Docker not reachable");
        return;
    }
    ensure_image();

    let dir = tempfile::tempdir().unwrap();
    let instance = format!("iso{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
    let mut sandbox_config = SandboxConfig::new(TOOL_IMAGE, dir.path());
    sandbox_config.runtime = agents_sandbox::test_runtime();
    sandbox_config.instance = instance.clone();
    sandbox_config.network = format!("agents-iso-{instance}");
    let _cleanup = Cleanup {
        instance: instance.clone(),
        network: sandbox_config.network.clone(),
    };
    let docker = Arc::new(DockerToolSandbox::connect(sandbox_config).unwrap());
    agentsd::app::prepare_sandbox(&docker).await;
    docker.health_check().await.unwrap();

    // Agent A has Google Drive with a stored refresh token; B does not.
    let google =
        "[google]\nclient_id = \"cid\"\napi_key = \"browser-key\"\nproject_number = \"1\"\n";
    let agents = format!(
        "{}{}",
        agent_toml("agent-a", "connectors = [\"gdrive\"]"),
        agent_toml("agent-b", "")
    );
    let text = config_text(dir.path(), google, &agents);
    std::fs::write(dir.path().join("agents.toml"), &text).unwrap();
    let config = agents_core::config::Config::load(&dir.path().join("agents.toml")).unwrap();
    let secrets = Secrets {
        discord_client_secret: Some(DISCORD_TOKEN.into()),
        google_client_secret: Some(GOOGLE_CLIENT_SECRET.into()),
        master_key: MASTER_KEY.into(),
        link_signing_key: "SECRET-LINK".into(),
    };
    let store = agents_store::Store::open(config.database_path())
        .await
        .unwrap();
    let key = MasterKey::from_base64(MASTER_KEY).unwrap();
    store
        .save_drive_credential(
            &id("agent-a"),
            &key,
            &SecretString::new(GOOGLE_REFRESH_TOKEN.to_owned()),
            &["https://www.googleapis.com/auth/drive.file".to_owned()],
        )
        .await
        .unwrap();
    let settings = GdriveSettings::from_config(&config, &secrets)
        .unwrap()
        .unwrap();
    let gdrive = Gdrive::new(settings, store.clone()).unwrap();
    drop(store);

    let p = Platform::with(Options {
        extra: google.into(),
        agents,
        sandbox: Some(docker.clone()),
        gdrive_tools: Some(gdrive.tools()),
        dir: Some(dir),
    })
    .await;
    p.bind("chan-a", "agent-a").await;
    p.bind("chan-b", "agent-b").await;

    // Agent A: write a marker file, then inspect the sandbox.
    p.provider.push_response(tool_use_response(&[(
        "a1",
        "bash",
        json!({"command": format!("echo {MARKER_A} > /workspace/marker.txt && cat /workspace/marker.txt")}),
    )]));
    p.provider.push_response(tool_use_response(&[(
        "a2",
        "bash",
        json!({"command": inspect_command()}),
    )]));
    p.provider
        .push_response(text_response("A finished private work"));
    assert_eq!(
        p.say("chan-a", "t", "agent A private request").await,
        "A finished private work"
    );

    // Agent B: inspect its sandbox (and look for A's marker everywhere).
    p.provider.push_response(tool_use_response(&[(
        "b1",
        "bash",
        json!({"command": inspect_command()}),
    )]));
    p.provider.push_response(text_response("B done"));
    assert_eq!(p.say("chan-b", "t", "agent B request").await, "B done");

    let reqs = p.requests();
    assert_eq!(reqs.len(), 5);
    let a_write = last_tool_result_text(&reqs[1]);
    assert!(a_write.contains(MARKER_A), "{a_write}");
    let a_inspect = last_tool_result_text(&reqs[2]);
    let b_inspect = last_tool_result_text(&reqs[4]);

    for (who, out) in [("A", &a_inspect), ("B", &b_inspect)] {
        assert!(
            out.contains("== end"),
            "{who}: inspection did not finish:\n{out}"
        );
        let env = section(out, "== env", "== ls");
        for var in [
            "ANTHROPIC_API_KEY",
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "AWS_BEARER_TOKEN_BEDROCK",
            "AWS_PROFILE",
            "DISCORD_BOT_TOKEN",
            "GOOGLE_CLIENT_SECRET",
            "AGENTS_MASTER_KEY",
            "AGENTS_LINK_SIGNING_KEY",
        ] {
            assert!(!env.contains(var), "{who}: `{var}` in sandbox env:\n{env}");
        }
        for secret in [
            GOOGLE_REFRESH_TOKEN,
            GOOGLE_CLIENT_SECRET,
            DISCORD_TOKEN,
            MASTER_KEY,
        ] {
            assert!(
                !out.contains(secret),
                "{who}: secret {secret} visible in sandbox:\n{out}"
            );
        }
        let hits = section(out, "== hits", "== aws");
        assert!(hits.trim().is_empty(), "{who}: files with secrets:\n{hits}");
        // The platform's database and data directory are not mounted.
        assert!(!out.contains("agents.db"), "{who}:\n{out}");
    }
    // A's workspace (and marker) is invisible to B.
    let b_marker = section(&b_inspect, "== marker", "== end");
    assert!(b_marker.trim().is_empty(), "B sees A's file:\n{b_marker}");
    assert!(!section(&b_inspect, "== ls", "== hits").contains("marker.txt"));
    assert!(section(&a_inspect, "== ls", "== hits").contains("marker.txt"));

    // Histories: B's requests carry nothing of A's conversation, and the
    // credentials never reach the model either.
    let b_text: String = reqs[3..]
        .iter()
        .map(|r| {
            format!(
                "{}{}",
                messages_json(r),
                serde_json::to_string(&r.system).unwrap()
            )
        })
        .collect();
    for needle in [
        "agent A private request",
        "A finished private work",
        MARKER_A,
    ] {
        assert!(
            !b_text.contains(needle),
            "B's model input contains `{needle}`"
        );
    }
    let all: String = reqs.iter().map(messages_json).collect();
    for secret in [
        GOOGLE_REFRESH_TOKEN,
        GOOGLE_CLIENT_SECRET,
        DISCORD_TOKEN,
        MASTER_KEY,
    ] {
        assert!(!all.contains(secret), "secret sent to the model");
    }
    // Only A was offered the Drive tools.
    assert!(
        tool_names(&reqs[0])
            .iter()
            .any(|n| n.starts_with("gdrive_"))
    );
    assert!(
        !tool_names(&reqs[3])
            .iter()
            .any(|n| n.starts_with("gdrive_"))
    );

    // Workspaces on the host: the marker is only in A's.
    let ws_a = p.agent("agent-a").workspace_dir;
    let ws_b = p.agent("agent-b").workspace_dir;
    assert!(ws_a.join("marker.txt").exists());
    assert!(!ws_b.join("marker.txt").exists());

    // Usage: each agent sees only its own calls.
    let now = Utc::now();
    let from = now - ChronoDuration::hours(1);
    let a = p
        .store
        .usage_summary(&id("agent-a"), from, now)
        .await
        .unwrap();
    let b = p
        .store
        .usage_summary(&id("agent-b"), from, now)
        .await
        .unwrap();
    assert_eq!((a.calls, b.calls), (3, 2));

    // Every run's container was removed.
    let left = Command::new("docker")
        .args([
            "ps",
            "-aq",
            "--filter",
            &format!("label={LABEL_INSTANCE}={instance}"),
        ])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&left.stdout).trim().is_empty());
}

/// `abcd` → `ab''cd` (inside single quotes: the same string to the shell).
fn split_quoted(s: &str) -> String {
    let mid = s.len() / 2;
    format!("{}''{}", &s[..mid], &s[mid..])
}

/// The text between two markers.
fn section<'a>(out: &'a str, start: &str, end: &str) -> &'a str {
    let s = out.find(start).map(|i| i + start.len()).unwrap_or(0);
    let e = out[s..].find(end).map(|i| s + i).unwrap_or(out.len());
    &out[s..e]
}
