//! Blind acceptance: platform startup with `[model_provider.openai]` does not
//! need `OPENAI_API_KEY` (platform-fixed-model D3: the table only overrides
//! the endpoint of tenant OpenAI keys). Runs the real `agentsd` binary with a
//! controlled environment.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const MASTER_KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
const FAKE_ANTHROPIC: &str = "sk-ant-test-FAKE-0123456789abcdef";
const FAKE_OPENAI: &str = "sk-test-FAKE-0123456789abcdef";

/// Runs `agentsd run` (killed after a few seconds if it keeps running) and
/// returns (exited successfully or was still running, combined output).
fn run(openai_key: Option<&str>) -> (bool, String) {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let path = dir.path().join("agents.toml");
    std::fs::write(
        &path,
        format!(
            "data_dir = \"{}\"\npublic_url = \"https://agents.example.com\"\n\
             [runtime_image]\nimage = \"x:1\"\n\
             [model_provider]\nkind = \"anthropic\"\nmodel = \"claude-opus-5-5\"\nprice.input_per_mtok_micros = 4000000\nprice.output_per_mtok_micros = 20000000\nprice.cache_write_per_mtok_micros = 5000000\nprice.cache_read_per_mtok_micros = 200000\n\
             [model_provider.openai]\n",
            data.display()
        ),
    )
    .unwrap();
    let log = dir.path().join("out.log");
    let f = std::fs::File::create(&log).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentsd"));
    cmd.arg("--config").arg(&path).arg("run");
    for k in [
        "AGENTS_CONFIG",
        "OPENAI_API_KEY",
        "AWS_BEARER_TOKEN_BEDROCK",
        "DISCORD_CLIENT_SECRET",
        "GOOGLE_CLIENT_SECRET",
    ] {
        cmd.env_remove(k);
    }
    cmd.env("AGENTS_MASTER_KEY", MASTER_KEY)
        .env(
            "AGENTS_LINK_SIGNING_KEY",
            "fake-link-signing-key-0123456789",
        )
        .env("ANTHROPIC_API_KEY", FAKE_ANTHROPIC)
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "debug")
        .env("DOCKER_HOST", "unix:///nonexistent/byok-docker.sock");
    if let Some(k) = openai_key {
        cmd.env("OPENAI_API_KEY", k);
    }
    let mut child = cmd
        .stdout(Stdio::from(f.try_clone().unwrap()))
        .stderr(Stdio::from(f))
        .spawn()
        .unwrap();
    let start = Instant::now();
    let ok = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st.success();
        }
        if start.elapsed() > Duration::from_secs(8) {
            let _ = child.kill();
            let _ = child.wait();
            break true;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    (ok, std::fs::read_to_string(&log).unwrap_or_default())
}

/// platform-fixed-model D3: `[model_provider.openai]` only overrides the
/// endpoint of tenant keys; the platform has no OpenAI credentials, so a
/// missing or empty `OPENAI_API_KEY` is never a startup error. (Later steps,
/// Docker here, may still fail for unrelated reasons.)
#[test]
fn missing_openai_api_key_is_not_a_startup_error() {
    let (_ok, s) = run(None);
    assert!(
        !s.contains("missing required environment variable OPENAI_API_KEY"),
        "{s}"
    );
    assert!(!s.contains(FAKE_ANTHROPIC), "{s}");
}

#[test]
fn empty_openai_api_key_is_not_a_startup_error() {
    let (_ok, s) = run(Some(""));
    assert!(
        !s.contains("missing required environment variable OPENAI_API_KEY"),
        "{s}"
    );
    assert!(!s.contains("OPENAI_API_KEY must not be empty"), "{s}");
}

#[test]
fn present_key_does_not_trigger_the_openai_error_or_leak() {
    // Later steps (Discord, Docker) may fail or keep running for unrelated
    // reasons; only the OpenAI check and secret hygiene are asserted.
    let (_ok, s) = run(Some(FAKE_OPENAI));
    assert!(!s.contains(FAKE_OPENAI), "key leaked:\n{s}");
    assert!(
        !s.contains("missing required environment variable OPENAI_API_KEY"),
        "{s}"
    );
}
