//! tenant-byok-providers 3.5 with the real Docker tool sandbox: an OpenAI
//! model (real `OpenAiProvider`, tenant key, fake Responses API server) runs
//! `bash` and the file editor in the agent's container and gets their
//! results back. Uses the tool image `agents-tools:dev` (built from
//! `images/tools` when missing). Skipped when no Docker engine is reachable.

mod common;

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use agents_agent_loop::tools::sandbox_tools;
use agents_agent_loop::{AgentLoop, Pricing, RunResult, TenantKeyResolver};
use agents_core::RunId;
use agents_core::sandbox::ToolSandbox;
use agents_model::ProviderSet;
use agents_sandbox::{DockerToolSandbox, LABEL_INSTANCE, LABEL_RUN, SandboxConfig};
use agents_store::{CredentialSource, KeyProvider, MasterKey, NewModelKey, SecretString};
use common::openai::{FakeOpenAi, TENANT_OPENAI_KEY, call_outputs, function_call, message};
use common::*;
use serde_json::json;

const TOOL_IMAGE: &str = "agents-tools:dev";
const MASTER: &str = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=";

fn docker_available() -> bool {
    Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn ensure_tool_image() {
    let present = Command::new("docker")
        .args(["image", "inspect", TOOL_IMAGE])
        .output()
        .is_ok_and(|o| o.status.success());
    if present {
        return;
    }
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../images/tools");
    let status = Command::new("docker")
        .args(["build", "-q", "-t", TOOL_IMAGE])
        .arg(&dir)
        .status();
    assert!(
        status.is_ok_and(|s| s.success()),
        "cannot build {TOOL_IMAGE}; run `docker build -t {TOOL_IMAGE} images/tools`"
    );
}

struct DockerEnv {
    sandbox: Arc<DockerToolSandbox>,
    instance: String,
}

impl DockerEnv {
    fn new(data_dir: &Path) -> Option<Self> {
        if !docker_available() {
            eprintln!("skipping: no Docker engine reachable");
            return None;
        }
        ensure_tool_image();
        let instance = format!("oai{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let mut config = SandboxConfig::new(TOOL_IMAGE, data_dir);
        config.runtime = agents_sandbox::test_runtime();
        config.network = format!("agents-oai-{instance}");
        config.instance = instance.clone();
        Some(Self {
            sandbox: Arc::new(DockerToolSandbox::connect(config).unwrap()),
            instance,
        })
    }
}

impl Drop for DockerEnv {
    fn drop(&mut self) {
        let label = format!("label={LABEL_INSTANCE}={}", self.instance);
        let ids = Command::new("docker")
            .args(["ps", "-aq", "--filter", &label])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        for id in ids.split_whitespace() {
            let _ = Command::new("docker").args(["rm", "-f", id]).output();
        }
        let _ = Command::new("docker")
            .args(["network", "rm", &self.sandbox.config().network])
            .output();
    }
}

fn containers_of_run(run_id: RunId) -> usize {
    let out = Command::new("docker")
        .args([
            "ps",
            "-aq",
            "--filter",
            &format!("label={LABEL_RUN}={run_id}"),
        ])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .count()
}

#[tokio::test]
async fn openai_model_uses_bash_and_the_editor_in_its_container() {
    let mut h = Harness::new().await;
    h.agent.model = "gpt-6.1-sol".into();
    h.agent.workspace_dir = h
        .dir
        .path()
        .join("agents")
        .join(h.agent.id.as_str())
        .join("workspace");
    let Some(env) = DockerEnv::new(h.dir.path()) else {
        return;
    };
    let master = MasterKey::from_base64(MASTER).unwrap();
    h.store
        .tenant(h.agent.tenant_id)
        .set_model_key(
            &master,
            &NewModelKey {
                provider: KeyProvider::OpenAi,
                key: SecretString::new(TENANT_OPENAI_KEY),
                created_by: "u1".into(),
            },
        )
        .await
        .unwrap();
    let api = FakeOpenAi::start().await;
    let resolver = TenantKeyResolver::new(
        h.store.clone(),
        master,
        ProviderSet::new(),
        agents_model::shared_http_client(),
    )
    .with_openai_base_url(api.base.clone());
    let lp = AgentLoop::with_resolver(
        Arc::new(resolver),
        h.store.clone(),
        Pricing::default(),
        h.limits,
    );

    api.push_output(vec![function_call(
        "c1",
        "bash",
        json!({"command": "echo hello-from-openai > note.txt && cat note.txt"}),
    )]);
    api.push_output(vec![function_call(
        "c2",
        "str_replace_based_edit_tool",
        json!({"command": "str_replace", "path": "/workspace/note.txt",
               "old_str": "hello", "new_str": "edited"}),
    )]);
    api.push_output(vec![function_call(
        "c3",
        "str_replace_based_edit_tool",
        json!({"command": "view", "path": "/workspace/note.txt"}),
    )]);
    api.push_output(vec![message("The note now says edited-from-openai.")]);

    let run_id = RunId::new();
    let mut input = h.input_with(
        run_id,
        thread("od1"),
        "write and edit a note",
        sandbox_tools(),
    );
    input.sandbox = env.sandbox.clone() as Arc<dyn ToolSandbox>;
    let out = lp.run(input).await;
    assert_eq!(
        out.result,
        RunResult::Reply {
            text: "The note now says edited-from-openai.".into(),
            incomplete: false
        }
    );
    assert_eq!(out.credential_source, Some(CredentialSource::Tenant));

    let reqs = api.requests();
    assert_eq!(reqs.len(), 4);
    let outputs = call_outputs(&reqs[3]);
    assert_eq!(outputs.len(), 3, "{outputs:?}");
    assert!(
        outputs[0].1.contains("hello-from-openai"),
        "{}",
        outputs[0].1
    );
    assert!(!outputs[1].1.starts_with("Error"), "{}", outputs[1].1);
    assert!(
        outputs[2].1.contains("edited-from-openai"),
        "{}",
        outputs[2].1
    );
    assert_eq!(
        std::fs::read_to_string(h.agent.workspace_dir.join("note.txt")).unwrap(),
        "edited-from-openai\n"
    );
    assert_eq!(containers_of_run(run_id), 0, "container removed");
    // The key never reached the sandbox: it is only in the request header.
    for r in &reqs {
        assert!(!r.body.to_string().contains(TENANT_OPENAI_KEY));
    }
}
