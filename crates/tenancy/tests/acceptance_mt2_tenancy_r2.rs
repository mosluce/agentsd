//! Acceptance tests (multi-tenancy wave 2, track C, round 2): agent
//! directory and quota tracker edges, black-box through the public API of
//! `agents-tenancy`.
//!
//! Round 2 covers racing creates, renames and slug collisions, writes
//! against unknown tenants / keys, workspaces recreated on load, external
//! reloads across tenants, spend of deleted agents, stale month entries and
//! tenants created after the startup rebuild.

use std::path::Path;
use std::sync::{Arc, Mutex};

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentKey, ResourceLimits, RunId, TenantId};
use agents_store::usage::next_month_start;
use agents_store::{AgentDefinition, Store, StoreError, UsageRecord};
use agents_tenancy::{
    AgentDirectory, DirectoryConfig, DirectoryError, DirectoryEvent, QuotaTracker, agent_dir,
    tenant_dir,
};
use chrono::{DateTime, Utc};
use tokio::sync::broadcast::error::TryRecvError;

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
        default_resources: ResourceLimits::default(),
    }
}

fn slug(s: &str) -> AgentId {
    AgentId::new(s).unwrap()
}

async fn setup() -> (
    tempfile::TempDir,
    Store,
    Arc<AgentDirectory>,
    TenantId,
    TenantId,
) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open_in_memory().await.unwrap();
    let a = store
        .operator()
        .ensure_tenant(agents_core::TenantId::random(), "A")
        .await
        .unwrap()
        .id;
    let b = store
        .operator()
        .ensure_tenant(agents_core::TenantId::random(), "B")
        .await
        .unwrap()
        .id;
    let directory = AgentDirectory::load(store.clone(), config(dir.path()))
        .await
        .unwrap();
    (dir, store, Arc::new(directory), a, b)
}

fn usage(agent: AgentKey, cost: u64) -> UsageRecord {
    UsageRecord {
        agent_key: agent,
        conversation_id: None,
        run_id: RunId::new(),
        provider: "anthropic".into(),
        model: "claude-opus-5-5".into(),
        input_tokens: 1,
        output_tokens: 1,
        cache_creation_tokens: 0,
        cache_read_tokens: 0,
        cost_micros: cost,
    }
}

fn agent_dirs(data_dir: &Path, tenant: TenantId) -> Vec<String> {
    let agents = tenant_dir(data_dir, tenant).join("agents");
    match std::fs::read_dir(agents) {
        Ok(rd) => rd
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => vec![],
    }
}

// ---------------------------------------------------------- directory

/// Two concurrent creates of the same slug in one tenant: exactly one
/// wins, one agent and one directory exist; the same slug in another
/// tenant is unaffected.
#[tokio::test]
async fn concurrent_creates_of_one_slug_yield_one_agent() {
    let (dir, _store, directory, a, b) = setup().await;
    let (r1, r2) = tokio::join!(
        directory.create(a, def("same")),
        directory.create(a, def("same"))
    );
    let oks = [&r1, &r2].iter().filter(|r| r.is_ok()).count();
    assert_eq!(oks, 1, "{r1:?} / {r2:?}");
    let err = [r1, r2].into_iter().find_map(Result::err).unwrap();
    assert!(
        matches!(err, DirectoryError::Store(StoreError::SlugTaken(_))),
        "{err:?}"
    );
    assert_eq!(directory.list(a).len(), 1);
    assert_eq!(agent_dirs(dir.path(), a).len(), 1);
    assert!(directory.create(b, def("same")).await.is_ok());
}

/// Renaming an agent moves the slug index and keeps the key and the
/// workspace (files stay); renaming onto a taken slug fails and changes
/// nothing, emitting no event.
#[tokio::test]
async fn rename_moves_slug_and_keeps_workspace() {
    let (_dir, _store, directory, a, _b) = setup().await;
    let x = directory.create(a, def("old")).await.unwrap();
    let y = directory.create(a, def("taken")).await.unwrap();
    std::fs::write(x.workspace_dir.join("f.txt"), "x").unwrap();
    let mut events = directory.subscribe();

    let renamed = directory
        .update(a, x.key, def("new"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(renamed.key, x.key);
    assert_eq!(renamed.workspace_dir, x.workspace_dir);
    assert!(renamed.workspace_dir.join("f.txt").is_file());
    assert!(directory.by_slug(a, &slug("old")).is_none());
    assert_eq!(directory.by_slug(a, &slug("new")).unwrap().key, x.key);
    assert_eq!(
        events.try_recv().unwrap(),
        DirectoryEvent::Updated {
            tenant_id: a,
            key: x.key
        }
    );

    let err = directory
        .update(a, x.key, def("taken"))
        .await
        .expect_err("slug collision must fail");
    assert!(
        matches!(err, DirectoryError::Store(StoreError::SlugTaken(_))),
        "{err:?}"
    );
    assert_eq!(directory.by_slug(a, &slug("new")).unwrap().key, x.key);
    assert_eq!(directory.by_slug(a, &slug("taken")).unwrap().key, y.key);
    assert!(matches!(events.try_recv(), Err(TryRecvError::Empty)));
}

/// Writes naming an unknown key or a tenant that does not exist change
/// nothing, create no directories and emit no events.
#[tokio::test]
async fn writes_against_unknown_keys_and_tenants_do_nothing() {
    let (dir, _store, directory, a, _b) = setup().await;
    let mut events = directory.subscribe();
    let ghost = AgentKey::random();
    assert!(
        directory
            .update(a, ghost, def("g"))
            .await
            .unwrap()
            .is_none()
    );
    assert!(!directory.set_disabled(a, ghost, true).await.unwrap());
    assert!(!directory.delete(a, ghost).await.unwrap());

    let nowhere = TenantId::random();
    assert!(
        directory.create(nowhere, def("x")).await.is_err(),
        "creating an agent in a tenant that does not exist must fail"
    );
    assert!(directory.list(nowhere).is_empty());
    assert!(!tenant_dir(dir.path(), nowhere).exists());
    assert!(matches!(events.try_recv(), Err(TryRecvError::Empty)));
}

/// Loading the directory recreates workspaces that are missing on disk
/// (e.g. a restored database on a fresh data directory).
#[tokio::test]
async fn load_recreates_missing_workspaces() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open_in_memory().await.unwrap();
    let a = store
        .operator()
        .ensure_tenant(agents_core::TenantId::random(), "A")
        .await
        .unwrap()
        .id;
    let b = store
        .operator()
        .ensure_tenant(agents_core::TenantId::random(), "B")
        .await
        .unwrap()
        .id;
    let ka = store.tenant(a).create_agent(def("x")).await.unwrap().key;
    let kb = store.tenant(b).create_agent(def("x")).await.unwrap().key;
    let directory = AgentDirectory::load(store.clone(), config(dir.path()))
        .await
        .unwrap();
    let xa = directory.by_slug(a, &slug("x")).unwrap();
    let xb = directory.by_slug(b, &slug("x")).unwrap();
    assert_eq!((xa.key, xb.key), (ka, kb));
    assert!(xa.workspace_dir.is_dir());
    assert!(xb.workspace_dir.is_dir());
    assert_ne!(xa.workspace_dir, xb.workspace_dir);
    assert!(!xa.workspace_dir.starts_with(&xb.workspace_dir));
    assert!(!xb.workspace_dir.starts_with(&xa.workspace_dir));
}

/// Deleting an agent removes only its own directory.
#[tokio::test]
async fn delete_removes_only_the_agents_directory() {
    let (dir, _store, directory, a, b) = setup().await;
    let x = directory.create(a, def("x")).await.unwrap();
    let y = directory.create(a, def("y")).await.unwrap();
    let twin = directory.create(b, def("x")).await.unwrap();
    assert!(directory.delete(a, x.key).await.unwrap());
    assert!(!agent_dir(dir.path(), a, x.key).exists());
    assert!(y.workspace_dir.is_dir());
    assert!(twin.workspace_dir.is_dir());
    assert!(tenant_dir(dir.path(), a).is_dir());
    assert!(directory.get(x.key).is_none());
    assert!(directory.by_slug(a, &slug("x")).is_none());
    assert_eq!(directory.by_slug(b, &slug("x")).unwrap().key, twin.key);
}

/// Reloading tenant A's key "as tenant B" (a wrong `AgentChanged`) keeps
/// A's agent; reloading a key changed in the store picks up the change.
#[tokio::test]
async fn reload_is_tenant_scoped() {
    let (_dir, store, directory, a, b) = setup().await;
    let x = directory.create(a, def("x")).await.unwrap();
    let mut events = directory.subscribe();
    directory.reload_agent(b, x.key).await.unwrap();
    assert_eq!(directory.get_in(a, x.key).as_ref(), Some(&x));
    assert!(directory.get_in(b, x.key).is_none());
    assert!(matches!(events.try_recv(), Err(TryRecvError::Empty)));

    let mut changed = def("x");
    changed.instructions = "changed elsewhere".into();
    store
        .tenant(a)
        .update_agent(x.key, changed)
        .await
        .unwrap()
        .unwrap();
    directory.reload_agent(a, x.key).await.unwrap();
    assert_eq!(
        directory.get_in(a, x.key).unwrap().instructions,
        "changed elsewhere"
    );
    assert_eq!(
        events.try_recv().unwrap(),
        DirectoryEvent::Updated {
            tenant_id: a,
            key: x.key
        }
    );
}

/// The derived key of a slug is not what identifies an agent: two tenants
/// with the same slug have different keys, and A's key looked up in B is
/// absent.
#[tokio::test]
async fn foreign_key_lookups_are_absent() {
    let (_dir, _store, directory, a, b) = setup().await;
    let xa = directory.create(a, def("assistant")).await.unwrap();
    let xb = directory.create(b, def("assistant")).await.unwrap();
    assert_ne!(xa.key, xb.key);
    assert!(directory.get_in(b, xa.key).is_none());
    assert!(directory.get_in(a, xb.key).is_none());
    assert_eq!(directory.list(a), vec![xa.clone()]);
    assert_eq!(directory.list(b), vec![xb.clone()]);
    // Disabling through the wrong tenant does nothing.
    assert!(!directory.set_disabled(b, xa.key, true).await.unwrap());
    assert!(!directory.get_in(a, xa.key).unwrap().disabled);
}

// --------------------------------------------------------------- quota

fn clock(offset: Arc<Mutex<chrono::Duration>>) -> agents_tenancy::Now {
    Arc::new(move || Utc::now() + *offset.lock().unwrap())
}

fn next_month(now: DateTime<Utc>) -> chrono::Duration {
    (next_month_start(now) - now) + chrono::Duration::minutes(1)
}

/// Usage of an agent deleted since still counts towards its tenant's
/// spend, before and after a rebuild.
#[tokio::test]
async fn spend_of_deleted_agents_counts() {
    let (_dir, store, directory, a, _b) = setup().await;
    let x = directory.create(a, def("x")).await.unwrap();
    store
        .tenant(a)
        .record_usage(&usage(x.key, 700))
        .await
        .unwrap();
    assert!(directory.delete(a, x.key).await.unwrap());
    let quota = QuotaTracker::new(store.clone(), 700);
    assert_eq!(quota.state(a).await.unwrap().spent_micros, 700);
    assert!(quota.exhausted(a).await);
    quota.rebuild().await.unwrap();
    assert_eq!(quota.state(a).await.unwrap().spent_micros, 700);
    assert!(quota.exhausted(a).await);
}

/// After the month changes, a record made against a stale entry does not
/// carry last month's spend over.
#[tokio::test]
async fn record_after_rollover_does_not_carry_old_spend() {
    let (_dir, store, directory, a, b) = setup().await;
    let x = directory.create(a, def("x")).await.unwrap();
    let offset = Arc::new(Mutex::new(chrono::Duration::zero()));
    let quota = QuotaTracker::with_clock(store.clone(), 1_000, clock(offset.clone()));
    quota.rebuild().await.unwrap();
    store
        .tenant(a)
        .record_usage(&usage(x.key, 1_000))
        .await
        .unwrap();
    quota.record(a, 1_000).await;
    assert!(quota.exhausted(a).await);

    *offset.lock().unwrap() = next_month(Utc::now());
    quota.record(a, 10).await;
    let state = quota.state(a).await.unwrap();
    assert!(
        state.spent_micros < 1_000,
        "last month's spend carried over: {state:?}"
    );
    assert!(!quota.exhausted(a).await);
    assert!(!quota.exhausted(b).await);
}

/// A tenant created after the startup rebuild gets its own override (or
/// the default) on first use, and records only touch their own tenant.
#[tokio::test]
async fn tenant_created_after_rebuild_and_record_isolation() {
    let (_dir, store, directory, a, _b) = setup().await;
    let quota = QuotaTracker::new(store.clone(), 5_000);
    quota.rebuild().await.unwrap();
    let late = store
        .operator()
        .ensure_tenant(agents_core::TenantId::random(), "L")
        .await
        .unwrap()
        .id;
    store
        .operator()
        .set_monthly_quota(late, Some(123))
        .await
        .unwrap();
    assert_eq!(quota.state(late).await.unwrap().quota_micros, 123);

    let x = directory.create(a, def("x")).await.unwrap();
    store
        .tenant(a)
        .record_usage(&usage(x.key, 4_000))
        .await
        .unwrap();
    quota.record(a, 4_000).await;
    assert_eq!(quota.state(a).await.unwrap().spent_micros, 4_000);
    assert_eq!(quota.state(late).await.unwrap().spent_micros, 0);
    assert_eq!(quota.state(a).await.unwrap().quota_micros, 5_000);
}

/// Removing a quota override falls back to the platform default after a
/// limits refresh.
#[tokio::test]
async fn removing_override_falls_back_to_default() {
    let (_dir, store, _directory, a, _b) = setup().await;
    let quota = QuotaTracker::new(store.clone(), 5_000);
    store
        .operator()
        .set_monthly_quota(a, Some(0))
        .await
        .unwrap();
    assert!(quota.exhausted(a).await);
    store.operator().set_monthly_quota(a, None).await.unwrap();
    quota.refresh_limits(a).await.unwrap();
    assert_eq!(quota.state(a).await.unwrap().quota_micros, 5_000);
    assert!(!quota.exhausted(a).await);
}
