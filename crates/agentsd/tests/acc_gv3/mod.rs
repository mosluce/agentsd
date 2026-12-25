//! Harness of the gvisor-sandbox isolation acceptance (task 6.1, blind
//! tester round 1): the daemon assembled like `agentsd run` (the `acc_mt5`
//! harness: two tenants with bots, console, event poller) on top of the real
//! Docker tool sandbox, prepared exactly like `agentsd run` prepares it
//! (`verify_sandbox_runtime`, then `prepare_sandbox`: container user,
//! orphan cleanup, egress network and probe).
//!
//! The runtime is `AGENTS_TEST_RUNTIME` (runsc in the Lima VM, runc on
//! macOS); assertions that only hold under gVisor are gated on it.
//!
//! Besides the daemon's own data, the platform directory holds the files a
//! real deployment keeps next to it: an `.env` with the model credentials
//! and Discord secrets, and a marker in `agents.toml`. None of it may ever be
//! reachable from a sandbox.

#![allow(dead_code)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use agents_agent_loop::testing::{text_response, tool_use_response};
use agents_agent_loop::{ConversationTarget, MessageContext, RunOutcome};
use agents_channel_discord::RouteOutcome;
use agents_core::config::Config;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentSpec, ResourceLimits, RunId, TenantId};
use agents_sandbox::{DockerToolSandbox, EgressProbe, LABEL_INSTANCE, SandboxConfig};
use serde_json::json;

use crate::acc_mt5::*;

pub const TOOL_IMAGE: &str = "agents-tools:dev";

/// Model credentials and platform secrets a deployment keeps in `.env`
/// next to `agents.toml` (fake values, greppable).
pub const MODEL_KEY: &str = "sk-ant-api03-GV3ISOMODELCREDENTIAL7f3e9a1b2c";
pub const AWS_SECRET: &str = "GV3ISOAWSSECRETACCESSKEY0b1c2d3e4f5a6b7c8d";
pub const BEDROCK_TOKEN: &str = "GV3ISOBEDROCKBEARERTOKEN99887766554433";
pub const LINK_KEY: &str = "GV3ISOLINKSIGNINGKEY5566778899aabbcc";
/// Appended to `agents.toml` as a comment.
pub const CONFIG_MARKER: &str = "GV3ISOCONFIGMARKER1234abcd";
/// In B's `writer` workspace.
pub const B_SECRET: &str = "GV3ISOBWORKSPACESECRET5a5a5a";
/// In A's other agent's workspace (same tenant, other agent).
pub const A_OTHER_SECRET: &str = "GV3ISOAOTHERAGENTSECRET6b6b";
/// In a sibling directory of the tenants inside `data_dir`.
pub const DATA_SIBLING_SECRET: &str = "GV3ISODATASIBLINGSECRET7c7c";

pub fn docker_available() -> bool {
    Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .output()
        .is_ok_and(|o| o.status.success())
}

pub fn ensure_image() {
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

pub fn runtime() -> String {
    agents_sandbox::test_runtime()
}

pub fn is_runsc() -> bool {
    runtime() == "runsc"
}

pub fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// `ab cd` → `'ab'' cd'`: the same single word to the shell, but the
/// command text does not contain the marker. `s` has no single quote.
pub fn split_quoted(s: &str) -> String {
    assert!(!s.contains('\''));
    let mid = s.len() / 2;
    format!("'{}''{}'", &s[..mid], &s[mid..])
}

/// Container ids matching every `label=value` filter (any state).
pub fn ids(filters: &[(&str, String)]) -> Vec<String> {
    let mut cmd = Command::new("docker");
    cmd.args(["ps", "-aq", "--no-trunc"]);
    for (k, v) in filters {
        cmd.args(["--filter", &format!("label={k}={v}")]);
    }
    let out = cmd.output().unwrap();
    text(&out.stdout)
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

pub fn labels_of(id: &str) -> HashMap<String, String> {
    let out = Command::new("docker")
        .args(["inspect", "--format", "{{json .Config.Labels}}", id])
        .output()
        .unwrap();
    serde_json::from_slice(&out.stdout).unwrap_or_default()
}

pub fn inspect_field(id: &str, format: &str) -> String {
    let out = Command::new("docker")
        .args(["inspect", "--format", format, id])
        .output()
        .unwrap();
    text(&out.stdout).trim().to_owned()
}

/// Removes every container and the network of the test's instance.
pub struct Cleanup {
    pub instance: String,
    pub network: String,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        for id in ids(&[(LABEL_INSTANCE, self.instance.clone())]) {
            let _ = Command::new("docker").args(["rm", "-f", &id]).output();
        }
        let _ = Command::new("docker")
            .args(["network", "rm", &self.network])
            .output();
    }
}

/// A fresh instance name; short, because it doubles as the egress network
/// (and bridge interface) name.
pub fn new_instance() -> String {
    format!("gv3i{}", &uuid::Uuid::new_v4().simple().to_string()[..9])
}

#[derive(Default)]
pub struct EnvOpts {
    /// Instance and egress network name (default: [`new_instance`]).
    pub instance: Option<String>,
    /// `[server] listen` port the egress probe tries on the host.
    pub platform_port: Option<u16>,
    pub probe: Option<Arc<dyn EgressProbe>>,
}

/// The assembled daemon on the real Docker sandbox.
pub struct Env {
    pub d: Daemon,
    pub docker: Arc<DockerToolSandbox>,
    pub instance: String,
    pub network: String,
    /// The platform directory (`agents.toml`, `.env`, `data/`).
    pub root: PathBuf,
    pub _cleanup: Cleanup,
}

/// `None` when no Docker engine is reachable (the caller skips).
pub async fn start(o: EnvOpts) -> Option<Env> {
    if !docker_available() {
        eprintln!("skipping: Docker not reachable");
        return None;
    }
    ensure_image();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let data = root.join("data");
    agentsd::app::prepare_data_dir(&data).unwrap();
    let instance = o.instance.unwrap_or_else(new_instance);
    let cleanup = Cleanup {
        instance: instance.clone(),
        network: instance.clone(),
    };

    // The platform's own configuration (as `agentsd run` reads it), with the
    // runtime under test.
    let platform_text = format!(
        "{}\n[sandbox]\nruntime = \"{}\"\n",
        config_text(&data),
        runtime()
    );
    let config = Config::parse(&platform_text).unwrap();
    let mut sc = SandboxConfig::from_platform(&config);
    assert_eq!(sc.runtime, runtime());
    sc.instance = instance.clone();
    sc.network = instance.clone();
    if let Some(p) = o.platform_port {
        sc.platform_port = p;
    }
    let mut docker = DockerToolSandbox::connect(sc).unwrap();
    if let Some(p) = o.probe {
        docker = docker.with_egress_probe(p);
    }
    let docker = Arc::new(docker);
    agentsd::app::verify_sandbox_runtime(&docker, config.sandbox.runtime)
        .await
        .expect("the test runtime is registered");
    agentsd::app::prepare_sandbox(&docker).await;

    let d = Daemon::start_with(Opts {
        sandbox: Some(docker.clone()),
        dir: Some(dir),
        ..Default::default()
    })
    .await;

    // Deployment files next to the daemon's configuration and data.
    std::fs::write(
        root.join(".env"),
        format!(
            "ANTHROPIC_API_KEY={MODEL_KEY}\nAWS_SECRET_ACCESS_KEY={AWS_SECRET}\n\
             AWS_BEARER_TOKEN_BEDROCK={BEDROCK_TOKEN}\nAGENTS_MASTER_KEY={MASTER_KEY}\n\
             DISCORD_CLIENT_SECRET={CLIENT_SECRET}\nAGENTS_LINK_KEY={LINK_KEY}\n"
        ),
    )
    .unwrap();
    let mut cfg = std::fs::read_to_string(&d.config_path).unwrap();
    cfg.push_str(&format!("\n# {CONFIG_MARKER}\n"));
    std::fs::write(&d.config_path, cfg).unwrap();
    let sibling = d.data_dir.join("backup");
    std::fs::create_dir_all(&sibling).unwrap();
    std::fs::write(sibling.join("dump.txt"), DATA_SIBLING_SECRET).unwrap();

    Some(Env {
        d,
        docker,
        network: instance.clone(),
        instance,
        root,
        _cleanup: cleanup,
    })
}

/// Every secret of the platform and of tenant B that no sandbox of A may
/// ever see (B's bot token included; A's own bot token too: the agent never
/// gets bot tokens).
pub fn secrets(env: &Env) -> Vec<String> {
    vec![
        env.d.a.token.clone(),
        env.d.b.token.clone(),
        MASTER_KEY.to_owned(),
        MASTER_KEY_RAW.to_owned(),
        CLIENT_SECRET.to_owned(),
        MODEL_KEY.to_owned(),
        AWS_SECRET.to_owned(),
        BEDROCK_TOKEN.to_owned(),
        LINK_KEY.to_owned(),
        CONFIG_MARKER.to_owned(),
        B_SECRET.to_owned(),
        A_OTHER_SECRET.to_owned(),
        DATA_SIBLING_SECRET.to_owned(),
        // B's agent instructions are stored in the database only.
        instructions("B", WRITER),
    ]
}

pub fn assert_none_in(what: &str, haystack: &str, needles: &[String]) {
    for n in needles {
        assert!(
            !haystack.contains(n.as_str()),
            "{what} contains the secret {n:?}:\n{haystack}"
        );
    }
}

/// Text of every `tool_result` block of a request's last message.
pub fn tool_results(req: &agents_model::MessagesRequest) -> String {
    let mut out = String::new();
    let Some(last) = req.messages.last() else {
        return out;
    };
    for block in last["content"].as_array().into_iter().flatten() {
        if block["type"] == "tool_result" {
            match &block["content"] {
                serde_json::Value::String(s) => out.push_str(s),
                serde_json::Value::Array(parts) => {
                    for p in parts {
                        if let Some(t) = p["text"].as_str() {
                            out.push_str(t);
                        }
                    }
                }
                _ => {}
            }
            out.push('\n');
        }
    }
    out
}

/// Every tool result the model ever received.
pub fn all_tool_results(env: &Env) -> String {
    env.d
        .provider
        .requests()
        .iter()
        .map(tool_results)
        .collect::<Vec<_>>()
        .join("\n")
}

impl Env {
    /// One message to tenant `f`'s `writer` through its bot: the model asks
    /// for one `bash` call with `cmd`, then answers. Returns the tool result.
    pub async fn bash_via_bot(&self, f: &Fx, cmd: &str) -> String {
        let before = self.d.provider.requests().len();
        self.d.provider.push_response(tool_use_response(&[(
            "t1",
            "bash",
            json!({"command": cmd}),
        )]));
        self.d.provider.push_response(text_response("done"));
        let o = self
            .d
            .route(f.id, msg(f.guild, f.chan, f.owner, "go"))
            .await;
        assert!(matches!(o, RouteOutcome::Dispatched(_)), "{o:?}");
        let reqs = self.d.provider.requests();
        assert_eq!(reqs.len(), before + 2, "one tool call, one answer");
        tool_results(&reqs[before + 1])
    }

    /// Creates an agent in `tenant` through the platform's directory.
    pub async fn create_agent(
        &self,
        tenant: TenantId,
        slug: &str,
        network: NetworkMode,
        resources: Option<ResourceLimits>,
    ) -> AgentSpec {
        let mut def = definition(slug, &instructions("X", slug));
        def.network = network;
        def.resources = resources;
        self.d.asm.directory.create(tenant, def).await.unwrap()
    }

    /// A run of `agent` through the platform's runner (as the scheduler
    /// starts one), with whatever the model was scripted to do.
    pub async fn run(&self, agent: &AgentSpec) -> RunOutcome {
        self.d
            .asm
            .runner
            .run(
                agent,
                ConversationTarget::New {
                    channel_kind: "discord".into(),
                    conversation_key: format!("gv3-{}", RunId::new()),
                },
                "go".into(),
                MessageContext::default(),
            )
            .await
    }

    /// Containers of this instance, optionally of one tenant.
    pub fn containers(&self, tenant: Option<TenantId>) -> Vec<String> {
        let mut f = vec![(LABEL_INSTANCE, self.instance.clone())];
        if let Some(t) = tenant {
            f.push((agents_sandbox::LABEL_TENANT, t.to_string()));
        }
        ids(&f)
    }

    /// Running containers of one run (by its run-id label).
    pub fn containers_of_run(&self, run: RunId) -> Vec<String> {
        ids(&[
            (LABEL_INSTANCE, self.instance.clone()),
            (agents_sandbox::LABEL_RUN, run.to_string()),
        ])
    }
}

pub async fn wait_for(what: &str, limit: Duration, mut done: impl FnMut() -> bool) {
    let start = std::time::Instant::now();
    while !done() {
        assert!(
            start.elapsed() < limit,
            "timed out after {limit:?} waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// `<section>` of an output made of `== name` headers.
pub fn section<'a>(out: &'a str, name: &str) -> &'a str {
    let head = format!("== {name}\n");
    let Some(start) = out.find(&head) else {
        return "";
    };
    let rest = &out[start + head.len()..];
    if rest.starts_with("== ") {
        return "";
    }
    match rest.find("\n== ") {
        Some(end) => &rest[..end],
        None => rest,
    }
}
