//! gvisor-sandbox wave 1, track B acceptance (independent tester, round 1).
//!
//! - 3.2: every directory the agent directory creates for tenant data
//!   (`tenants`, `<tenant>`, `agents`, `<agent>`, `workspace`) is `0700`,
//!   for several tenants and agents, also when recreated on load;
//! - 3.3: converging an old layout tightens exactly those levels to
//!   `0700`, never follows a symlink planted anywhere in the layout (its
//!   target, and everything below it, keeps its mode), never descends into
//!   or changes a workspace's contents, and never touches a directory owned
//!   by another uid.

use std::fs::{self, Permissions};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use agents_core::ResourceLimits;
use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, TenantId};
use agents_store::{AgentDefinition, Store};
use agents_tenancy::{
    AgentDirectory, ConvergeReport, DirectoryConfig, converge_tenant_permissions, tenant_dir,
};

fn mode(p: &Path) -> u32 {
    fs::symlink_metadata(p).unwrap().mode() & 0o7777
}

fn mkdir(p: &Path, m: u32) {
    fs::create_dir_all(p).unwrap();
    fs::set_permissions(p, Permissions::from_mode(m)).unwrap();
}

fn uid_of(p: &Path) -> u32 {
    fs::symlink_metadata(p).unwrap().uid()
}

/// `<root>/data` (0700) and `<root>/outside` (0777, outside data_dir).
struct Layout {
    _root: tempfile::TempDir,
    data: PathBuf,
    outside: PathBuf,
    uid: u32,
}

fn layout() -> Layout {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data");
    let outside = root.path().join("outside");
    mkdir(&data, 0o700);
    mkdir(&outside, 0o777);
    let uid = uid_of(&data);
    Layout {
        _root: root,
        data,
        outside,
        uid,
    }
}

/// An old-style layout: levels `0755`, workspace `0777`.
fn old_agent(data: &Path, tenant: &str, agent: &str) -> PathBuf {
    let t = data.join("tenants").join(tenant);
    mkdir(&data.join("tenants"), 0o755);
    mkdir(&t, 0o755);
    mkdir(&t.join("agents"), 0o755);
    mkdir(&t.join("agents").join(agent), 0o755);
    let ws = t.join("agents").join(agent).join("workspace");
    mkdir(&ws, 0o777);
    ws
}

fn levels(ws: &Path) -> Vec<PathBuf> {
    ws.ancestors().take(5).map(Path::to_path_buf).collect()
}

// ------------------------------------------------------------------ 3.3

#[test]
fn old_layout_of_many_tenants_becomes_0700_and_second_pass_is_a_no_op() {
    let l = layout();
    let mut all = Vec::new();
    for t in ["t1", "t2", "t3"] {
        for a in ["a1", "a2"] {
            all.push(old_agent(&l.data, t, a));
        }
    }
    let report = converge_tenant_permissions(&l.data, l.uid);
    for ws in &all {
        for p in levels(ws) {
            assert_eq!(mode(&p), 0o700, "{}", p.display());
        }
    }
    assert_eq!(report.errors, 0);
    assert_eq!(report.foreign, 0);
    // tenants + 3 * (tenant + agents) + 6 * (agent + workspace)
    assert_eq!(report.changed, 1 + 3 * 2 + 6 * 2);
    assert_eq!(
        converge_tenant_permissions(&l.data, l.uid),
        ConvergeReport::default()
    );
    // data_dir itself is untouched by this step (and still private).
    assert_eq!(mode(&l.data), 0o700);
}

#[test]
fn workspace_contents_are_never_changed() {
    let l = layout();
    let ws = old_agent(&l.data, "t", "a");
    // Agent files that look like the layout, at several depths.
    let nested = ws.join("tenants/x/agents/y/workspace");
    mkdir(&nested, 0o777);
    for p in nested.ancestors().take(5) {
        fs::set_permissions(p, Permissions::from_mode(0o777)).unwrap();
    }
    let sub = ws.join("project");
    mkdir(&sub, 0o755);
    let file = ws.join("notes.txt");
    fs::write(&file, "n").unwrap();
    fs::set_permissions(&file, Permissions::from_mode(0o666)).unwrap();
    let script = ws.join("run.sh");
    fs::write(&script, "#!/bin/sh").unwrap();
    fs::set_permissions(&script, Permissions::from_mode(0o775)).unwrap();

    converge_tenant_permissions(&l.data, l.uid);

    assert_eq!(mode(&ws), 0o700);
    for p in nested.ancestors().take(5) {
        assert_eq!(mode(p), 0o777, "{}", p.display());
    }
    assert_eq!(mode(&sub), 0o755);
    assert_eq!(mode(&file), 0o666);
    assert_eq!(mode(&script), 0o775);
}

/// A symlink planted at every level of the layout, all pointing out of
/// data_dir: neither the links nor their targets (or anything below the
/// targets) change, and the walk reports no error.
#[test]
fn planted_symlinks_at_every_level_are_not_followed() {
    let l = layout();
    // Target tree outside data_dir that looks like a tenant.
    let fake_tenant = l.outside.join("fake-tenant");
    let fake_ws = fake_tenant.join("agents/fa/workspace");
    mkdir(&fake_tenant, 0o777);
    mkdir(&fake_tenant.join("agents"), 0o777);
    mkdir(&fake_tenant.join("agents/fa"), 0o777);
    mkdir(&fake_ws, 0o777);
    let secret_file = l.outside.join("secret.txt");
    fs::write(&secret_file, "s").unwrap();
    fs::set_permissions(&secret_file, Permissions::from_mode(0o666)).unwrap();

    let real_ws = old_agent(&l.data, "t1", "a1");
    let tenants = l.data.join("tenants");
    // tenant level
    symlink(&fake_tenant, tenants.join("t-link")).unwrap();
    // agents level
    mkdir(&tenants.join("t2"), 0o755);
    symlink(fake_tenant.join("agents"), tenants.join("t2/agents")).unwrap();
    // agent level
    symlink(
        fake_tenant.join("agents/fa"),
        tenants.join("t1/agents/a-link"),
    )
    .unwrap();
    // workspace level
    mkdir(&tenants.join("t1/agents/a2"), 0o755);
    symlink(&fake_ws, tenants.join("t1/agents/a2/workspace")).unwrap();
    // a symlink to a file and a dangling one
    symlink(&secret_file, tenants.join("t1/agents/a-file")).unwrap();
    symlink(l.outside.join("nowhere"), tenants.join("t-dangling")).unwrap();

    let report = converge_tenant_permissions(&l.data, l.uid);

    assert_eq!(mode(&l.outside), 0o777);
    for p in [
        &fake_tenant,
        &fake_tenant.join("agents"),
        &fake_tenant.join("agents/fa"),
        &fake_ws,
    ] {
        assert_eq!(mode(p), 0o777, "{} must not change", p.display());
    }
    assert_eq!(mode(&secret_file), 0o666);
    assert!(!l.outside.join("nowhere").exists());
    for link in [
        "t-link",
        "t2/agents",
        "t1/agents/a-link",
        "t1/agents/a2/workspace",
        "t1/agents/a-file",
        "t-dangling",
    ] {
        assert!(
            fs::symlink_metadata(tenants.join(link))
                .unwrap()
                .file_type()
                .is_symlink(),
            "{link} must stay a symlink"
        );
    }
    // The real directories next to the links are still converged.
    for p in levels(&real_ws) {
        assert_eq!(mode(&p), 0o700, "{}", p.display());
    }
    assert_eq!(mode(&tenants.join("t2")), 0o700);
    assert_eq!(mode(&tenants.join("t1/agents/a2")), 0o700);
    assert_eq!(report.errors, 0);
}

/// A symlink pointing at another tenant's (real) workspace inside data_dir
/// is not followed either: that workspace's contents stay as they are.
#[test]
fn symlink_to_another_tenants_workspace_does_not_reach_its_contents() {
    let l = layout();
    let victim = old_agent(&l.data, "victim", "v");
    let inner = victim.join("inner");
    mkdir(&inner, 0o777);
    let attacker = l.data.join("tenants/attacker/agents/x");
    mkdir(&attacker, 0o755);
    // `workspace` of the attacker points into the victim's workspace.
    symlink(&inner, attacker.join("workspace")).unwrap();
    converge_tenant_permissions(&l.data, l.uid);
    assert_eq!(mode(&inner), 0o777);
}

#[test]
fn symlinked_tenants_directory_is_left_alone() {
    let l = layout();
    let ws = old_agent(&l.outside, "t", "a");
    symlink(l.outside.join("tenants"), l.data.join("tenants")).unwrap();
    let report = converge_tenant_permissions(&l.data, l.uid);
    assert_eq!(report.changed, 0);
    for p in levels(&ws) {
        let expect = if p.ends_with("workspace") {
            0o777
        } else {
            0o755
        };
        assert_eq!(mode(&p), expect, "{}", p.display());
    }
}

#[test]
fn directories_of_another_owner_are_neither_changed_nor_entered() {
    let l = layout();
    let ws = old_agent(&l.data, "t", "a");
    let other = l.uid.wrapping_add(1);
    let report = converge_tenant_permissions(&l.data, other);
    assert_eq!(report.changed, 0);
    assert_eq!(mode(&l.data.join("tenants")), 0o755);
    assert_eq!(mode(&ws), 0o777);
}

#[test]
fn odd_entries_and_missing_or_non_directory_tenants_do_not_fail() {
    let l = layout();
    // Missing.
    assert_eq!(
        converge_tenant_permissions(&l.data, l.uid),
        ConvergeReport::default()
    );
    // `tenants` is a file.
    let tenants = l.data.join("tenants");
    fs::write(&tenants, "x").unwrap();
    fs::set_permissions(&tenants, Permissions::from_mode(0o666)).unwrap();
    let r = converge_tenant_permissions(&l.data, l.uid);
    assert_eq!(r.changed, 0);
    assert_eq!(mode(&tenants), 0o666);
    fs::remove_file(&tenants).unwrap();
    // Files where directories are expected.
    mkdir(&tenants.join("t/agents"), 0o755);
    fs::write(tenants.join("stray"), "x").unwrap();
    fs::write(tenants.join("t/agents/stray"), "x").unwrap();
    fs::set_permissions(
        tenants.join("t/agents/stray"),
        Permissions::from_mode(0o666),
    )
    .unwrap();
    let r = converge_tenant_permissions(&l.data, l.uid);
    assert_eq!(r.errors, 0);
    assert_eq!(mode(&tenants.join("t/agents/stray")), 0o666);
    assert_eq!(mode(&tenants.join("t/agents")), 0o700);
}

// ------------------------------------------------------------------ 3.2

fn def(slug: &str) -> AgentDefinition {
    AgentDefinition {
        slug: AgentId::new(slug).unwrap(),
        name: format!("Agent {slug}"),
        model: "claude-opus-5-5".into(),
        effort: Effort::Medium,
        network: NetworkMode::None,
        instructions: format!("You are {slug}."),
        connectors: vec![],
        resources: None,
        disabled: false,
    }
}

fn config(dir: &Path) -> DirectoryConfig {
    DirectoryConfig {
        data_dir: dir.to_path_buf(),
        default_resources: ResourceLimits {
            cpus: 0.5,
            memory_mb: 256,
            pids: 64,
        },
    }
}

async fn tenants(store: &Store) -> (TenantId, TenantId) {
    let a = store.operator().create_tenant("A", "oa").await.unwrap().id;
    let b = store.operator().create_tenant("B", "ob").await.unwrap().id;
    (a, b)
}

#[tokio::test]
async fn agent_directories_of_all_tenants_are_0700_and_not_world_accessible() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let store = Store::open_in_memory().await.unwrap();
    let (a, b) = tenants(&store).await;
    let directory = AgentDirectory::load(store.clone(), config(&data))
        .await
        .unwrap();
    let mut specs = Vec::new();
    for (t, slug) in [(a, "assistant"), (a, "helper"), (b, "assistant")] {
        specs.push(directory.create(t, def(slug)).await.unwrap());
    }
    for s in &specs {
        let lv = levels(&s.workspace_dir);
        assert_eq!(lv[4], data.join("tenants"));
        assert_eq!(lv[3], tenant_dir(&data, s.tenant_id));
        for p in &lv {
            let m = mode(p);
            assert_eq!(m, 0o700, "{}", p.display());
            assert_eq!(m & 0o077, 0, "{} open to others", p.display());
        }
    }

    // Workspaces removed behind the platform's back come back private on
    // load.
    fs::remove_dir_all(data.join("tenants")).unwrap();
    let _again = AgentDirectory::load(store.clone(), config(&data))
        .await
        .unwrap();
    for s in &specs {
        for p in levels(&s.workspace_dir) {
            assert_eq!(mode(&p), 0o700, "{}", p.display());
        }
    }
}
