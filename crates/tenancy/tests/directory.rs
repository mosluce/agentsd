//! Multi-tenancy 4.1: the agent directory (cache, scoped lookups,
//! write-through, events, workspaces).

use std::path::Path;
use std::sync::{Arc, Mutex};

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentKey, ResourceLimits, RunId, TenantId};
use agents_store::{AgentDefinition, NewRun, Store, StoreError, TriggerKind, UsageRecord};
use agents_tenancy::{
    AgentDirectory, DirectoryConfig, DirectoryEvent, RunCanceller, agent_trace_dir, tenant_dir,
    tenant_trace_dir, workspace_dir,
};
use async_trait::async_trait;
use chrono::{Duration, Utc};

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

async fn setup() -> (tempfile::TempDir, Store, AgentDirectory, TenantId, TenantId) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open_in_memory().await.unwrap();
    let a = store.operator().create_tenant("A", "oa").await.unwrap().id;
    let b = store.operator().create_tenant("B", "ob").await.unwrap().id;
    let directory = AgentDirectory::load(store.clone(), config(dir.path()))
        .await
        .unwrap();
    (dir, store, directory, a, b)
}

#[derive(Default)]
struct RecordingCanceller {
    agents: Mutex<Vec<AgentKey>>,
    tenants: Mutex<Vec<TenantId>>,
}

#[async_trait]
impl RunCanceller for RecordingCanceller {
    async fn cancel_agent(&self, _tenant: TenantId, key: AgentKey) -> usize {
        self.agents.lock().unwrap().push(key);
        1
    }
    async fn cancel_tenant(&self, tenant: TenantId) -> usize {
        self.tenants.lock().unwrap().push(tenant);
        0
    }
}

#[tokio::test]
async fn same_slug_in_two_tenants_gets_separate_non_nested_workspaces() {
    let (dir, _store, directory, a, b) = setup().await;
    let sa = directory.create(a, def("assistant")).await.unwrap();
    let sb = directory.create(b, def("assistant")).await.unwrap();
    let other = directory.create(a, def("helper")).await.unwrap();

    assert_ne!(sa.key, sb.key);
    assert_eq!(sa.workspace_dir, workspace_dir(dir.path(), a, sa.key));
    assert_eq!(sb.workspace_dir, workspace_dir(dir.path(), b, sb.key));
    let all = [&sa.workspace_dir, &sb.workspace_dir, &other.workspace_dir];
    for (i, x) in all.iter().enumerate() {
        assert!(
            x.is_dir(),
            "workspace created with the agent: {}",
            x.display()
        );
        assert!(x.starts_with(tenant_dir(dir.path(), if i == 1 { b } else { a })));
        for (j, y) in all.iter().enumerate() {
            if i != j {
                assert!(!x.starts_with(y) && !y.starts_with(x), "{x:?} / {y:?}");
            }
        }
    }

    // Lookups are tenant-scoped.
    let slug = AgentId::new("assistant").unwrap();
    assert_eq!(directory.by_slug(a, &slug).unwrap().key, sa.key);
    assert_eq!(directory.by_slug(b, &slug).unwrap().key, sb.key);
    assert!(directory.get_in(a, sb.key).is_none());
    assert!(directory.get_in(b, sa.key).is_none());
    assert_eq!(directory.get(sb.key).unwrap().tenant_id, b);
    assert_eq!(
        directory
            .list(a)
            .iter()
            .map(|s| s.id.as_str().to_owned())
            .collect::<Vec<_>>(),
        ["assistant", "helper"]
    );
    // Platform default resources apply when the definition has none.
    assert_eq!(sa.resources.memory_mb, 256);
}

#[tokio::test]
async fn changes_only_affect_later_lookups() {
    let (_dir, store, directory, a, _b) = setup().await;
    let before = directory.create(a, def("writer")).await.unwrap();

    let mut changed = def("writer");
    changed.instructions = "New instructions.".into();
    changed.effort = Effort::High;
    let after = directory
        .update(a, before.key, changed)
        .await
        .unwrap()
        .unwrap();

    // A spec taken before the change (a run in progress) keeps the old
    // values; later lookups see the new ones, without touching the store.
    assert_eq!(before.instructions, "You are writer.");
    assert_eq!(after.instructions, "New instructions.");
    assert_eq!(
        directory.get_in(a, before.key).unwrap().instructions,
        "New instructions."
    );
    assert_eq!(
        store
            .tenant(a)
            .agent_record(before.key)
            .await
            .unwrap()
            .unwrap()
            .definition
            .instructions,
        "New instructions."
    );
    // The workspace does not move.
    assert_eq!(after.workspace_dir, before.workspace_dir);

    // Renaming updates the slug index.
    let renamed = directory
        .update(a, before.key, def("editor"))
        .await
        .unwrap()
        .unwrap();
    assert!(
        directory
            .by_slug(a, &AgentId::new("writer").unwrap())
            .is_none()
    );
    assert_eq!(
        directory
            .by_slug(a, &AgentId::new("editor").unwrap())
            .unwrap()
            .key,
        renamed.key
    );

    // Disable / enable.
    assert!(directory.set_disabled(a, before.key, true).await.unwrap());
    assert!(directory.get_in(a, before.key).unwrap().disabled);
    assert!(directory.set_disabled(a, before.key, false).await.unwrap());
    assert!(!directory.get_in(a, before.key).unwrap().disabled);
}

#[tokio::test]
async fn writes_of_another_tenant_are_rejected() {
    let (_dir, _store, directory, a, b) = setup().await;
    let sa = directory.create(a, def("mine")).await.unwrap();
    assert!(
        directory
            .update(b, sa.key, def("x"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(!directory.set_disabled(b, sa.key, true).await.unwrap());
    assert!(!directory.delete(b, sa.key).await.unwrap());
    let still = directory.get_in(a, sa.key).unwrap();
    assert_eq!(still.id.as_str(), "mine");
    assert!(!still.disabled);
    assert!(still.workspace_dir.is_dir());
}

#[tokio::test]
async fn duplicate_slug_is_reported_and_nothing_is_cached() {
    let (_dir, _store, directory, a, _b) = setup().await;
    directory.create(a, def("dup")).await.unwrap();
    let err = directory.create(a, def("dup")).await.unwrap_err();
    assert!(matches!(
        err,
        agents_tenancy::DirectoryError::Store(StoreError::SlugTaken(_))
    ));
    assert_eq!(directory.list(a).len(), 1);
}

#[tokio::test]
async fn delete_cancels_runs_removes_files_and_keeps_usage() {
    let (dir, store, directory, a, _b) = setup().await;
    let canceller = Arc::new(RecordingCanceller::default());
    let weak = Arc::downgrade(&canceller);
    directory.set_canceller(weak);
    let spec = directory.create(a, def("gone")).await.unwrap();
    std::fs::write(spec.workspace_dir.join("note.txt"), "x").unwrap();
    store
        .tenant(a)
        .record_usage(&UsageRecord {
            agent_key: spec.key,
            conversation_id: None,
            run_id: RunId::new(),
            provider: "anthropic".into(),
            model: "claude-opus-5-5".into(),
            input_tokens: 1,
            output_tokens: 1,
            cache_creation_tokens: 0,
            cache_read_tokens: 0,
            cost_micros: 77,
        })
        .await
        .unwrap();
    let mut events = directory.subscribe();

    assert!(directory.delete(a, spec.key).await.unwrap());
    assert_eq!(*canceller.agents.lock().unwrap(), [spec.key]);
    assert!(directory.get_in(a, spec.key).is_none());
    assert!(directory.by_slug(a, &spec.id).is_none());
    assert!(!spec.workspace_dir.exists());
    assert!(
        !workspace_dir(dir.path(), a, spec.key)
            .parent()
            .unwrap()
            .exists()
    );
    assert!(
        store
            .tenant(a)
            .agent_record(spec.key)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        events.recv().await.unwrap(),
        DirectoryEvent::Deleted {
            tenant_id: a,
            key: spec.key
        }
    );
    let usage = store
        .tenant(a)
        .usage_summary(Some(spec.key), Utc::now() - Duration::hours(1), Utc::now())
        .await
        .unwrap();
    assert_eq!(usage.cost_micros, 77);
    // A second delete finds nothing.
    assert!(!directory.delete(a, spec.key).await.unwrap());
    // The slug is free again.
    directory.create(a, def("gone")).await.unwrap();
}

#[tokio::test]
async fn writes_broadcast_events_after_the_cache_is_updated() {
    let (_dir, _store, directory, a, _b) = setup().await;
    let mut events = directory.subscribe();
    let spec = directory.create(a, def("ev")).await.unwrap();
    let e = events.recv().await.unwrap();
    assert_eq!(
        e,
        DirectoryEvent::Created {
            tenant_id: a,
            key: spec.key
        }
    );
    assert!(directory.get_in(a, spec.key).is_some());
    directory.set_disabled(a, spec.key, true).await.unwrap();
    assert_eq!(
        events.recv().await.unwrap(),
        DirectoryEvent::Updated {
            tenant_id: a,
            key: spec.key
        }
    );
}

#[tokio::test]
async fn load_reads_every_tenant_and_creates_missing_workspaces() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open_in_memory().await.unwrap();
    let a = store.operator().create_tenant("A", "oa").await.unwrap().id;
    let b = store.operator().create_tenant("B", "ob").await.unwrap().id;
    let ra = store.tenant(a).create_agent(def("x")).await.unwrap();
    let rb = store.tenant(b).create_agent(def("x")).await.unwrap();

    let directory = AgentDirectory::load(store.clone(), config(dir.path()))
        .await
        .unwrap();
    let sa = directory.get_in(a, ra.key).unwrap();
    let sb = directory.get_in(b, rb.key).unwrap();
    assert!(sa.workspace_dir.is_dir() && sb.workspace_dir.is_dir());
    assert_ne!(sa.workspace_dir, sb.workspace_dir);

    // A change made outside the directory is picked up on reload.
    let mut changed = def("x");
    changed.disabled = true;
    store
        .tenant(a)
        .update_agent(ra.key, changed)
        .await
        .unwrap()
        .unwrap();
    assert!(!directory.get_in(a, ra.key).unwrap().disabled);
    directory.reload_agent(a, ra.key).await.unwrap();
    assert!(directory.get_in(a, ra.key).unwrap().disabled);
    store.tenant(a).delete_agent(ra.key).await.unwrap();
    directory.reload_agent(a, ra.key).await.unwrap();
    assert!(directory.get_in(a, ra.key).is_none());
    // Reloading with the wrong tenant does not drop another tenant's agent.
    directory.reload_agent(a, rb.key).await.unwrap();
    assert!(directory.get_in(b, rb.key).is_some());
}

#[tokio::test]
async fn removing_a_tenant_drops_its_agents_and_files_only() {
    let (dir, _store, directory, a, b) = setup().await;
    let canceller = Arc::new(RecordingCanceller::default());
    let weak = Arc::downgrade(&canceller);
    directory.set_canceller(weak);
    let sa = directory.create(a, def("one")).await.unwrap();
    let sb = directory.create(b, def("one")).await.unwrap();

    let removed = directory.remove_tenant(a).await;
    assert_eq!(removed, [sa.key]);
    assert_eq!(*canceller.tenants.lock().unwrap(), [a]);
    assert!(directory.list(a).is_empty());
    assert!(!tenant_dir(dir.path(), a).exists());
    assert!(directory.get_in(b, sb.key).is_some());
    assert!(sb.workspace_dir.is_dir());
}

/// gvisor-sandbox 3.2: the directories created for an agent are `0700` at
/// every level (tenants, tenant, agents, agent, workspace), also when they
/// are recreated on load.
#[tokio::test]
async fn agent_directories_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let levels = |ws: &Path| -> Vec<std::path::PathBuf> {
        ws.ancestors().take(5).map(Path::to_path_buf).collect()
    };
    let (dir, store, directory, a, _b) = setup().await;
    let spec = directory.create(a, def("assistant")).await.unwrap();
    let paths = levels(&spec.workspace_dir);
    assert_eq!(paths[4], dir.path().join("tenants"));
    for p in &paths {
        assert_eq!(mode(p), 0o700, "{}", p.display());
    }

    // Removed behind the platform's back: recreated private on load.
    std::fs::remove_dir_all(dir.path().join("tenants")).unwrap();
    let _fresh = AgentDirectory::load(store.clone(), config(dir.path()))
        .await
        .unwrap();
    for p in &paths {
        assert_eq!(mode(p), 0o700, "{}", p.display());
    }
}

/// A trace file of `key` under `<data_dir>/runs/<tenant>/<key>/<date>/`
/// and its `runs` row.
async fn traced_run(
    dir: &Path,
    store: &Store,
    tenant: TenantId,
    key: AgentKey,
) -> (RunId, std::path::PathBuf) {
    let run_id = RunId::new();
    let file = agent_trace_dir(dir, tenant, key)
        .join("2026-11-19")
        .join(format!("{run_id}.jsonl"));
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "{}\n").unwrap();
    store
        .tenant(tenant)
        .start_agent_run(&NewRun {
            run_id,
            agent_key: key,
            conversation_id: None,
            channel_kind: Some("discord".into()),
            trigger: TriggerKind::Message,
            schedule_id: None,
            trace_path: Some(file.strip_prefix(dir).unwrap().display().to_string()),
        })
        .await
        .unwrap();
    store
        .tenant(tenant)
        .record_usage(&UsageRecord {
            agent_key: key,
            conversation_id: None,
            run_id,
            provider: "anthropic".into(),
            model: "claude-opus-5-5".into(),
            input_tokens: 1,
            output_tokens: 1,
            cache_creation_tokens: 0,
            cache_read_tokens: 0,
            cost_micros: 5,
        })
        .await
        .unwrap();
    (run_id, file)
}

/// run-cost-trace 4.5: deleting an agent removes its traces only; its run
/// and usage records stay.
#[tokio::test]
async fn delete_removes_the_agents_traces_and_keeps_run_records() {
    let (dir, store, directory, a, _b) = setup().await;
    let gone = directory.create(a, def("gone")).await.unwrap();
    let kept = directory.create(a, def("kept")).await.unwrap();
    let (run, file) = traced_run(dir.path(), &store, a, gone.key).await;
    let (_, other) = traced_run(dir.path(), &store, a, kept.key).await;

    assert!(directory.delete(a, gone.key).await.unwrap());
    assert!(!file.exists());
    assert!(!agent_trace_dir(dir.path(), a, gone.key).exists());
    assert!(other.exists(), "other agents' traces stay");
    let record = store
        .operator()
        .get_run(&run.to_string())
        .await
        .unwrap()
        .expect("the run record stays");
    assert_eq!(record.agent_key, gone.key);
    assert_eq!(
        store
            .operator()
            .run_usage(&run.to_string())
            .await
            .unwrap()
            .len(),
        1
    );
}

/// run-cost-trace 4.5: removing a tenant removes `runs/<tenant>/`; other
/// tenants' traces and the records stay.
#[tokio::test]
async fn removing_a_tenant_removes_its_traces_and_keeps_run_records() {
    let (dir, store, directory, a, b) = setup().await;
    let sa = directory.create(a, def("one")).await.unwrap();
    let sb = directory.create(b, def("one")).await.unwrap();
    let (run, _) = traced_run(dir.path(), &store, a, sa.key).await;
    let (_, other) = traced_run(dir.path(), &store, b, sb.key).await;

    directory.remove_tenant(a).await;
    assert!(!tenant_trace_dir(dir.path(), a).exists());
    assert!(other.exists());
    assert!(
        store
            .operator()
            .get_run(&run.to_string())
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        store
            .operator()
            .run_usage(&run.to_string())
            .await
            .unwrap()
            .len(),
        1
    );
}
