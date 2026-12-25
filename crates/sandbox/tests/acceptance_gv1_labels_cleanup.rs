//! Acceptance (gvisor-sandbox track C, round 1): container labels and the
//! label-based cleanups of `DockerToolSandbox` on a real engine (tasks 4.1,
//! 4.2, 4.3; design D4 / D5). Skips when Docker is not reachable.
//!
//! Black-box: public API plus the docker CLI.

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::Once;
use std::time::Duration;

use agents_core::sandbox::{NetworkMode, ToolSandbox};
use agents_core::testing::agent_spec;
use agents_core::{AgentId, AgentKey, AgentSpec, RunId, TenantId};
use agents_sandbox::{
    DockerToolSandbox, LABEL_AGENT, LABEL_AGENT_KEY, LABEL_INSTANCE, LABEL_MANAGED, LABEL_RUN,
    LABEL_TENANT, SandboxConfig,
};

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
        if !present {
            let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../images/tools");
            let ok = Command::new("docker")
                .args(["build", "-q", "-t", TOOL_IMAGE])
                .arg(&dir)
                .status()
                .is_ok_and(|s| s.success());
            assert!(ok, "cannot build {TOOL_IMAGE}");
        }
    });
}

fn ids(filters: &[(&str, String)]) -> Vec<String> {
    let mut cmd = Command::new("docker");
    cmd.args(["ps", "-aq"]);
    for (k, v) in filters {
        cmd.args(["--filter", &format!("label={k}={v}")]);
    }
    let out = cmd.output().unwrap();
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

fn exists(id: &str) -> bool {
    Command::new("docker")
        .args(["inspect", id])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn labels_of(id: &str) -> HashMap<String, String> {
    let out = Command::new("docker")
        .args(["inspect", "--format", "{{json .Config.Labels}}", id])
        .output()
        .unwrap();
    serde_json_labels(&String::from_utf8_lossy(&out.stdout))
}

/// Minimal parser for `{"k":"v",...}` (no serde_json in this crate's
/// dev-dependencies); label values here never contain quotes or commas.
fn serde_json_labels(s: &str) -> HashMap<String, String> {
    let s = s.trim().trim_start_matches('{').trim_end_matches('}');
    s.split("\",\"")
        .filter(|p| !p.is_empty())
        .filter_map(|pair| {
            let pair = pair.trim_matches('"');
            let (k, v) = pair.split_once("\":\"")?;
            Some((k.to_owned(), v.to_owned()))
        })
        .collect()
}

/// `docker create` a container by hand with exactly `labels`.
fn hand_made(labels: &[(&str, String)]) -> String {
    let mut cmd = Command::new("docker");
    cmd.arg("create");
    for (k, v) in labels {
        cmd.args(["--label", &format!("{k}={v}")]);
    }
    cmd.args([TOOL_IMAGE, "true"]);
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Removes the listed containers and every container of the instances.
struct Cleanup {
    instances: Vec<String>,
    extra: std::sync::Mutex<Vec<String>>,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let mut all: Vec<String> = self.extra.lock().unwrap().clone();
        for i in &self.instances {
            all.extend(ids(&[(LABEL_INSTANCE, i.clone())]));
        }
        for id in all {
            let _ = Command::new("docker").args(["rm", "-f", &id]).output();
        }
    }
}

struct Env {
    _data: tempfile::TempDir,
    ws: tempfile::TempDir,
    me: DockerToolSandbox,
    me_name: String,
    other: DockerToolSandbox,
    other_name: String,
    cleanup: Cleanup,
}

impl Env {
    fn new() -> Self {
        let data = tempfile::tempdir().unwrap();
        let mk = || {
            let name = format!("gv1s{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
            let mut c = SandboxConfig::new(TOOL_IMAGE, data.path());
            c.runtime = agents_sandbox::test_runtime();
            c.instance = name.clone();
            (DockerToolSandbox::connect(c).unwrap(), name)
        };
        let (me, me_name) = mk();
        let (other, other_name) = mk();
        Self {
            ws: tempfile::tempdir().unwrap(),
            cleanup: Cleanup {
                instances: vec![me_name.clone(), other_name.clone()],
                extra: Default::default(),
            },
            _data: data,
            me,
            me_name,
            other,
            other_name,
        }
    }

    fn agent(&self, tenant: TenantId, slug: &str) -> AgentSpec {
        let mut a = agent_spec(slug);
        a.tenant_id = tenant;
        a.key = AgentKey::derive(tenant, &AgentId::new(slug).unwrap());
        a.workspace_dir = self.ws.path().join(tenant.to_string()).join(slug);
        a
    }

    fn track(&self, id: &str) {
        self.cleanup.extra.lock().unwrap().push(id.to_owned());
    }
}

/// A container left behind (session leaked so nothing removes it).
async fn leftover(sb: &DockerToolSandbox, agent: &AgentSpec, run: RunId) -> String {
    let s = sb.start(agent, run, NetworkMode::None).await.unwrap();
    std::mem::forget(s);
    let found = ids(&[(LABEL_RUN, run.to_string())]);
    assert_eq!(found.len(), 1, "{found:?}");
    found[0].clone()
}

macro_rules! require_docker {
    () => {
        if !docker_available() {
            eprintln!("skipping: Docker not reachable");
            return;
        }
        ensure_image();
    };
}

#[tokio::test]
async fn run_container_carries_exactly_the_documented_labels() {
    require_docker!();
    let env = Env::new();
    let t = TenantId::random();
    let a = env.agent(t, "writer");
    let run = RunId::new();
    let session = env.me.start(&a, run, NetworkMode::None).await.unwrap();
    let found = ids(&[(LABEL_RUN, run.to_string())]);
    assert_eq!(found.len(), 1);
    let l = labels_of(&found[0]);
    let ours: HashMap<&str, &str> = l
        .iter()
        .filter(|(k, _)| k.starts_with("agents-hosting."))
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let tid = t.to_string();
    let key = a.key.to_string();
    let rid = run.to_string();
    let expected: HashMap<&str, &str> = HashMap::from([
        (LABEL_MANAGED, "true"),
        (LABEL_INSTANCE, env.me_name.as_str()),
        (LABEL_TENANT, tid.as_str()),
        (LABEL_AGENT_KEY, key.as_str()),
        (LABEL_AGENT, "writer"),
        (LABEL_RUN, rid.as_str()),
    ]);
    assert_eq!(ours, expected);
    assert_eq!(LABEL_TENANT, "agents-hosting.tenant-id");
    assert_eq!(LABEL_AGENT_KEY, "agents-hosting.agent-key");
    session.stop().await.unwrap();
    assert!(ids(&[(LABEL_RUN, run.to_string())]).is_empty());
}

/// Two tenants with slug `writer`, another agent of A, A's writer under
/// another instance, and a hand-made managed container with only the slug
/// label of `writer` and tenant A: removing A's writer removes exactly A's
/// writer container of this instance.
#[tokio::test]
async fn remove_by_agent_never_selects_by_slug_or_crosses_tenant_or_instance() {
    require_docker!();
    let env = Env::new();
    let (ta, tb) = (TenantId::random(), TenantId::random());
    let wa = env.agent(ta, "writer");
    let oa = env.agent(ta, "other");
    let wb = env.agent(tb, "writer");
    let c_wa = leftover(&env.me, &wa, RunId::new()).await;
    let c_wa2 = leftover(&env.me, &wa, RunId::new()).await;
    let c_oa = leftover(&env.me, &oa, RunId::new()).await;
    let c_wb = leftover(&env.me, &wb, RunId::new()).await;
    let c_wa_other = leftover(&env.other, &wa, RunId::new()).await;
    let slug_only = hand_made(&[
        (LABEL_MANAGED, "true".into()),
        (LABEL_INSTANCE, env.me_name.clone()),
        (LABEL_TENANT, ta.to_string()),
        (LABEL_AGENT, "writer".into()),
        (LABEL_RUN, RunId::new().to_string()),
    ]);
    env.track(&slug_only);

    let n = env.me.remove_by_agent(ta, wa.key).await.unwrap();
    assert_eq!(n, 2);
    assert!(!exists(&c_wa) && !exists(&c_wa2));
    for (id, what) in [
        (&c_oa, "A's other agent"),
        (&c_wb, "B's writer"),
        (&c_wa_other, "other instance"),
        (&slug_only, "slug-only container"),
    ] {
        assert!(exists(id), "{what} must be kept");
    }
    // Idempotent.
    assert_eq!(env.me.remove_by_agent(ta, wa.key).await.unwrap(), 0);
    // B's key under tenant A selects nothing (key alone is not enough).
    assert_eq!(env.me.remove_by_agent(ta, wb.key).await.unwrap(), 0);
    assert!(exists(&c_wb));
}

#[tokio::test]
async fn remove_by_tenant_removes_all_of_a_and_nothing_of_b_or_other_instances() {
    require_docker!();
    let env = Env::new();
    let (ta, tb) = (TenantId::random(), TenantId::random());
    let wa = env.agent(ta, "writer");
    let oa = env.agent(ta, "other");
    let wb = env.agent(tb, "writer");
    let a1 = leftover(&env.me, &wa, RunId::new()).await;
    let a2 = leftover(&env.me, &oa, RunId::new()).await;
    // A running session of B (not leaked: still in use).
    let rb = RunId::new();
    let b_session = env.me.start(&wb, rb, NetworkMode::None).await.unwrap();
    let b_id = ids(&[(LABEL_RUN, rb.to_string())])[0].clone();
    let a_other = leftover(&env.other, &wa, RunId::new()).await;
    // Unmanaged look-alike of tenant A in this instance.
    let unmanaged = hand_made(&[
        (LABEL_INSTANCE, env.me_name.clone()),
        (LABEL_TENANT, ta.to_string()),
        (LABEL_AGENT_KEY, wa.key.to_string()),
    ]);
    env.track(&unmanaged);

    let n = env.me.remove_by_tenant(ta).await.unwrap();
    assert_eq!(n, 2);
    assert!(!exists(&a1) && !exists(&a2));
    assert!(exists(&b_id), "B's running container kept");
    assert!(exists(&a_other), "other instance kept");
    assert!(exists(&unmanaged), "unmanaged container kept");

    // B's session still works.
    let out = b_session
        .exec(
            agents_core::sandbox::ExecRequest::shell("echo alive"),
            Duration::from_secs(30),
        )
        .await
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "alive");
    b_session.stop().await.unwrap();
}

/// The sweep: stale + inactive + this instance + managed => removed; an
/// active run, another instance, an unmanaged look-alike and a fresh
/// container are kept.
#[tokio::test]
async fn sweep_orphans_keeps_active_fresh_foreign_and_unmanaged() {
    require_docker!();
    let env = Env::new();
    let t = TenantId::random();
    let w = env.agent(t, "writer");
    let (active, stale, foreign) = (RunId::new(), RunId::new(), RunId::new());
    let c_active = leftover(&env.me, &w, active).await;
    let c_stale = leftover(&env.me, &w, stale).await;
    let c_foreign = leftover(&env.other, &w, foreign).await;
    let unmanaged = hand_made(&[
        (LABEL_INSTANCE, env.me_name.clone()),
        (LABEL_RUN, RunId::new().to_string()),
    ]);
    env.track(&unmanaged);
    let is_active = move |r: RunId| r == active;

    // Everything is fresh under the production threshold (120 s).
    let n = env
        .me
        .sweep_orphans(&is_active, Duration::from_secs(120))
        .await
        .unwrap();
    assert_eq!(n, 0);
    assert!(exists(&c_stale), "fresh container kept");

    tokio::time::sleep(Duration::from_secs(7)).await;
    let fresh = RunId::new();
    let c_fresh = leftover(&env.me, &w, fresh).await;
    let n = env
        .me
        .sweep_orphans(&is_active, Duration::from_secs(4))
        .await
        .unwrap();
    assert_eq!(n, 1);
    assert!(!exists(&c_stale), "stale orphan removed");
    for (id, what) in [
        (&c_active, "active run"),
        (&c_foreign, "other instance"),
        (&unmanaged, "unmanaged"),
        (&c_fresh, "fresh container"),
    ] {
        assert!(exists(id), "{what} must be kept");
    }
}

/// remove_run and the startup cleanup stay within the instance, even for
/// the same run id.
#[tokio::test]
async fn run_and_startup_cleanup_stay_within_the_instance() {
    require_docker!();
    let env = Env::new();
    let t = TenantId::random();
    let w = env.agent(t, "writer");
    let run = RunId::new();
    let mine = {
        let s = env.me.start(&w, run, NetworkMode::None).await.unwrap();
        std::mem::forget(s);
        ids(&[
            (LABEL_RUN, run.to_string()),
            (LABEL_INSTANCE, env.me_name.clone()),
        ])[0]
            .clone()
    };
    let theirs = {
        let s = env.other.start(&w, run, NetworkMode::None).await.unwrap();
        std::mem::forget(s);
        ids(&[
            (LABEL_RUN, run.to_string()),
            (LABEL_INSTANCE, env.other_name.clone()),
        ])[0]
            .clone()
    };
    env.me.remove_run(&w, run).await.unwrap();
    assert!(!exists(&mine));
    assert!(exists(&theirs), "same run id, other instance: kept");

    let again = leftover(&env.me, &w, RunId::new()).await;
    assert_eq!(env.me.cleanup_orphans().await.unwrap(), 1);
    assert!(!exists(&again));
    assert!(exists(&theirs));
}
