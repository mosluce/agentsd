//! Shared helpers for the Docker-backed tool sandbox tests.

#![allow(dead_code)]

use std::process::Command;
use std::time::{Duration, Instant};

use agents_core::RunId;
use agents_sandbox::LABEL_RUN;
use bollard::Docker;

pub fn image_present(image: &str) -> bool {
    Command::new("docker")
        .args(["image", "inspect", image])
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Whether a Docker engine answers (`docker info`; honours `DOCKER_HOST`).
pub fn docker_available() -> bool {
    Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Env var that turns a missing Docker engine into a test failure instead of
/// a skip; `scripts/test-linux.sh` sets it so the gVisor isolation tests can
/// never pass silently on the Lima VM.
pub const REQUIRE_DOCKER_ENV: &str = "AGENTS_TEST_REQUIRE_DOCKER";

/// True when a Docker-backed test should return early: no engine is
/// reachable (CI points `DOCKER_HOST` at a missing socket). Panics instead
/// when `AGENTS_TEST_REQUIRE_DOCKER=1`.
pub fn skip_without_docker() -> bool {
    if docker_available() {
        return false;
    }
    assert!(
        std::env::var(REQUIRE_DOCKER_ENV).as_deref() != Ok("1"),
        "no Docker engine reachable but {REQUIRE_DOCKER_ENV}=1"
    );
    eprintln!("SKIPPED: no Docker engine reachable");
    true
}

pub fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

pub fn docker() -> Docker {
    Docker::connect_with_local_defaults().unwrap()
}

/// Ids of all containers (any state) labelled with `run_id`.
pub fn containers_of_run(run_id: RunId) -> Vec<String> {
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
        .map(str::to_owned)
        .collect()
}

pub async fn wait_until<F, Fut>(limit: Duration, mut cond: F) -> Result<(), ()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = Instant::now() + limit;
    loop {
        if cond().await {
            return Ok(());
        }
        if Instant::now() > deadline {
            return Err(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}
