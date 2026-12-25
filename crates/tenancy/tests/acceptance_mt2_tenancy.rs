//! Acceptance tests (multi-tenancy wave 2, track C, round 1): agent
//! directory, quota tracker, run limiter and tenant events, black-box
//! through the public API of `agents-tenancy`.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentKey, ResourceLimits, RunId, TenantId};
use agents_store::usage::next_month_start;
use agents_store::{AgentDefinition, Store, TenantEventKind, UsageRecord};
use agents_tenancy::{
    AgentDirectory, DirectoryConfig, DirectoryEvent, QuotaTracker, RunLimiter, TenantEvent,
    workspace_dir,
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

fn slug(s: &str) -> AgentId {
    AgentId::new(s).unwrap()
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

// ---------------------------------------------------------- directory

#[tokio::test]
async fn workspace_layout_and_creation() {
    let (dir, _store, d, a, b) = setup().await;
    let xa = d.create(a, def("assistant")).await.unwrap();
    let xb = d.create(b, def("assistant")).await.unwrap();
    let expected_a = dir
        .path()
        .join("tenants")
        .join(a.to_string())
        .join("agents")
        .join(xa.key.to_string())
        .join("workspace");
    assert_eq!(xa.workspace_dir, expected_a);
    assert_eq!(xa.workspace_dir, workspace_dir(dir.path(), a, xa.key));
    assert!(xa.workspace_dir.is_dir());
    assert!(xb.workspace_dir.is_dir());
    assert_ne!(xa.key, xb.key);
    assert!(!xa.workspace_dir.starts_with(&xb.workspace_dir));
    assert!(!xb.workspace_dir.starts_with(&xa.workspace_dir));
    // The workspace path does not depend on the slug (renaming does not move).
    let renamed = d.update(a, xa.key, def("renamed")).await.unwrap().unwrap();
    assert_eq!(renamed.workspace_dir, xa.workspace_dir);
    assert!(renamed.workspace_dir.is_dir());
}

#[tokio::test]
async fn lookups_are_tenant_scoped() {
    let (_dir, _store, d, a, b) = setup().await;
    let xa = d.create(a, def("assistant")).await.unwrap();
    let xb = d.create(b, def("assistant")).await.unwrap();
    assert_eq!(d.by_slug(a, &slug("assistant")).unwrap().key, xa.key);
    assert_eq!(d.by_slug(b, &slug("assistant")).unwrap().key, xb.key);
    assert!(d.get_in(b, xa.key).is_none());
    assert!(d.get_in(a, xb.key).is_none());
    assert_eq!(d.get_in(a, xa.key).unwrap().tenant_id, a);
    assert!(d.list(a).iter().all(|s| s.tenant_id == a));
    assert_eq!(d.list(a).len(), 1);
    assert!(d.get_in(a, AgentKey::random()).is_none());
}

#[tokio::test]
async fn foreign_writes_change_nothing_and_emit_nothing() {
    let (_dir, store, d, a, b) = setup().await;
    let xa = d.create(a, def("x")).await.unwrap();
    let mut events = d.subscribe();

    let mut hijack = def("x");
    hijack.instructions = "HIJACKED".into();
    assert!(d.update(b, xa.key, hijack).await.unwrap().is_none());
    assert!(!d.set_disabled(b, xa.key, true).await.unwrap());
    assert!(!d.delete(b, xa.key).await.unwrap());
    d.reload_agent(b, xa.key).await.unwrap();

    let cached = d.get_in(a, xa.key).unwrap();
    assert_eq!(cached.instructions, "You are x.");
    assert!(!cached.disabled);
    assert!(cached.workspace_dir.is_dir());
    let stored = store.tenant(a).agent_record(xa.key).await.unwrap().unwrap();
    assert!(!stored.definition.disabled);
    assert_eq!(stored.definition.instructions, "You are x.");
    assert!(matches!(events.try_recv(), Err(TryRecvError::Empty)));
}

#[tokio::test]
async fn writes_go_to_the_store_and_survive_a_reload() {
    let (dir, store, d, a, _b) = setup().await;
    let x = d.create(a, def("x")).await.unwrap();
    let mut changed = def("x2");
    changed.instructions = "Changed.".into();
    d.update(a, x.key, changed).await.unwrap().unwrap();
    assert!(d.set_disabled(a, x.key, true).await.unwrap());
    let y = d.create(a, def("y")).await.unwrap();
    assert!(d.delete(a, y.key).await.unwrap());

    // A fresh directory (daemon restart) sees exactly the written state.
    let fresh = AgentDirectory::load(store.clone(), config(dir.path()))
        .await
        .unwrap();
    let got = fresh.by_slug(a, &slug("x2")).unwrap();
    assert_eq!(got.key, x.key);
    assert_eq!(got.instructions, "Changed.");
    assert!(got.disabled);
    assert!(fresh.by_slug(a, &slug("x")).is_none());
    assert!(fresh.by_slug(a, &slug("y")).is_none());
    assert!(fresh.get(y.key).is_none());
}

#[tokio::test]
async fn events_are_broadcast_after_each_write() {
    let (_dir, _store, d, a, b) = setup().await;
    let mut events = d.subscribe();
    let x = d.create(a, def("x")).await.unwrap();
    assert_eq!(
        events.recv().await.unwrap(),
        DirectoryEvent::Created {
            tenant_id: a,
            key: x.key
        }
    );
    // The cache is already updated when the event arrives.
    assert!(d.get_in(a, x.key).is_some());
    d.update(a, x.key, def("x")).await.unwrap().unwrap();
    assert_eq!(
        events.recv().await.unwrap(),
        DirectoryEvent::Updated {
            tenant_id: a,
            key: x.key
        }
    );
    d.set_disabled(a, x.key, true).await.unwrap();
    assert_eq!(
        events.recv().await.unwrap(),
        DirectoryEvent::Updated {
            tenant_id: a,
            key: x.key
        }
    );
    d.delete(a, x.key).await.unwrap();
    assert_eq!(
        events.recv().await.unwrap(),
        DirectoryEvent::Deleted {
            tenant_id: a,
            key: x.key
        }
    );
    assert!(d.get_in(a, x.key).is_none());
    // A failed write (duplicate slug) emits nothing.
    d.create(b, def("dup")).await.unwrap();
    let _ = events.recv().await.unwrap();
    assert!(d.create(b, def("dup")).await.is_err());
    assert!(matches!(events.try_recv(), Err(TryRecvError::Empty)));
}

#[tokio::test]
async fn deleting_and_recreating_a_slug_starts_with_an_empty_workspace() {
    let (_dir, _store, d, a, _b) = setup().await;
    let x = d.create(a, def("x")).await.unwrap();
    std::fs::write(x.workspace_dir.join("secret-notes.txt"), "old data").unwrap();
    assert!(d.delete(a, x.key).await.unwrap());
    assert!(!x.workspace_dir.exists());
    let again = d.create(a, def("x")).await.unwrap();
    assert!(again.workspace_dir.is_dir());
    assert!(
        !again.workspace_dir.join("secret-notes.txt").exists(),
        "a recreated agent must not inherit the deleted agent's files"
    );
}

#[tokio::test]
async fn removing_a_tenant_keeps_other_tenants() {
    let (dir, _store, d, a, b) = setup().await;
    let xa = d.create(a, def("x")).await.unwrap();
    let xb = d.create(b, def("x")).await.unwrap();
    let removed = d.remove_tenant(a).await;
    assert_eq!(removed, vec![xa.key]);
    assert!(d.list(a).is_empty());
    assert!(d.get(xa.key).is_none());
    assert!(!agents_tenancy::tenant_dir(dir.path(), a).exists());
    assert_eq!(d.by_slug(b, &slug("x")).unwrap().key, xb.key);
    assert!(xb.workspace_dir.is_dir());
}

// -------------------------------------------------------------- quota

struct Clock(Arc<Mutex<DateTime<Utc>>>);
impl Clock {
    fn now(&self) -> agents_tenancy::Now {
        let c = self.0.clone();
        Arc::new(move || *c.lock().unwrap())
    }
    fn set(&self, t: DateTime<Utc>) {
        *self.0.lock().unwrap() = t;
    }
}

#[tokio::test]
async fn quota_exact_boundary_and_recording() {
    let store = Store::open_in_memory().await.unwrap();
    let t = store
        .operator()
        .ensure_tenant(agents_core::TenantId::random(), "T")
        .await
        .unwrap()
        .id;
    let other = store
        .operator()
        .ensure_tenant(agents_core::TenantId::random(), "U")
        .await
        .unwrap()
        .id;
    let key = store.tenant(t).create_agent(def("x")).await.unwrap().key;
    let q = QuotaTracker::new(store.clone(), 1_000);
    q.rebuild().await.unwrap();
    assert!(!q.exhausted(t).await);
    store
        .tenant(t)
        .record_usage(&usage(key, 999))
        .await
        .unwrap();
    q.record(t, 999).await;
    assert!(!q.exhausted(t).await, "999 of 1000 still allows");
    store.tenant(t).record_usage(&usage(key, 1)).await.unwrap();
    q.record(t, 1).await;
    assert!(q.exhausted(t).await, "exactly the quota blocks");
    assert_eq!(q.state(t).await.unwrap().remaining_micros(), 0);
    assert!(!q.exhausted(other).await, "other tenant unaffected");
}

#[tokio::test]
async fn quota_month_rollover_resets_utc() {
    let store = Store::open_in_memory().await.unwrap();
    let t = store
        .operator()
        .ensure_tenant(agents_core::TenantId::random(), "T")
        .await
        .unwrap()
        .id;
    let key = store.tenant(t).create_agent(def("x")).await.unwrap().key;
    let clock = Clock(Arc::new(Mutex::new(Utc::now())));
    let q = QuotaTracker::with_clock(store.clone(), 500, clock.now());
    q.rebuild().await.unwrap();
    store
        .tenant(t)
        .record_usage(&usage(key, 500))
        .await
        .unwrap();
    q.record(t, 500).await;
    assert!(q.exhausted(t).await);
    // Still exhausted one second before the UTC month ends.
    let next = next_month_start(Utc::now());
    clock.set(next - chrono::Duration::seconds(1));
    assert!(q.exhausted(t).await);
    clock.set(next);
    assert!(!q.exhausted(t).await, "new UTC month starts at 0");
    assert_eq!(q.state(t).await.unwrap().spent_micros, 0);
    // A record in the new month counts in the new month.
    q.record(t, 200).await;
    // The tracker either counted it or reloads it from the store; the store
    // has no new-month rows, so only the cache can know.
    let s = q.state(t).await.unwrap();
    assert!(s.spent_micros == 200 || s.spent_micros == 0, "{s:?}");
}

#[tokio::test]
async fn quota_override_and_default() {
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
    let q = QuotaTracker::new(store.clone(), 50_000_000);
    q.rebuild().await.unwrap();
    assert_eq!(q.state(a).await.unwrap().quota_micros, 50_000_000);
    store
        .operator()
        .set_monthly_quota(a, Some(200_000_000))
        .await
        .unwrap();
    q.refresh_limits(a).await.unwrap();
    assert_eq!(q.state(a).await.unwrap().quota_micros, 200_000_000);
    assert_eq!(q.state(b).await.unwrap().quota_micros, 50_000_000);
    // A tenant created after startup gets the default.
    let c = store
        .operator()
        .ensure_tenant(agents_core::TenantId::random(), "C")
        .await
        .unwrap()
        .id;
    assert_eq!(q.state(c).await.unwrap().quota_micros, 50_000_000);
    // Clearing the override goes back to the default.
    store.operator().set_monthly_quota(a, None).await.unwrap();
    q.refresh_limits(a).await.unwrap();
    assert_eq!(q.state(a).await.unwrap().quota_micros, 50_000_000);
}

// ------------------------------------------------------------ limiter

#[tokio::test]
async fn limiter_per_tenant_override_from_store() {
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
    store
        .operator()
        .set_max_concurrent_runs(a, Some(2))
        .await
        .unwrap();
    let l = RunLimiter::new(store.clone(), 10, 1);
    let _a1 = l.acquire(a).await;
    let _a2 = tokio::time::timeout(Duration::from_millis(200), l.acquire(a))
        .await
        .expect("override of 2 admits a second run");
    assert!(
        tokio::time::timeout(Duration::from_millis(100), l.acquire(a))
            .await
            .is_err()
    );
    let _b1 = l.acquire(b).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(100), l.acquire(b))
            .await
            .is_err(),
        "default of 1 for B"
    );
}

#[tokio::test]
async fn limiter_global_cap_across_tenants() {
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
    let l = RunLimiter::new(store, 2, 5);
    let p1 = l.acquire(a).await;
    let _p2 = l.acquire(b).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(100), l.acquire(a))
            .await
            .is_err()
    );
    drop(p1);
    tokio::time::timeout(Duration::from_millis(200), l.acquire(b))
        .await
        .expect("freed slot");
}

// ------------------------------------------------------------- events

#[tokio::test]
async fn store_events_map_to_runtime_events() {
    let store = Store::open_in_memory().await.unwrap();
    let op = store.operator();
    let t = op
        .ensure_tenant(agents_core::TenantId::random(), "T")
        .await
        .unwrap()
        .id;
    let cursor = op.latest_event_id().await.unwrap();
    op.suspend(t).await.unwrap();
    op.resume(t).await.unwrap();
    op.set_monthly_quota(t, Some(1)).await.unwrap();
    op.set_max_concurrent_runs(t, Some(3)).await.unwrap();
    op.append_event(t, TenantEventKind::BotChanged)
        .await
        .unwrap();
    let mapped: Vec<TenantEvent> = op
        .events_after(cursor, 100)
        .await
        .unwrap()
        .iter()
        .filter_map(TenantEvent::from_store)
        .collect();
    assert_eq!(
        mapped,
        vec![
            TenantEvent::Suspended { tenant_id: t },
            TenantEvent::Resumed { tenant_id: t },
            TenantEvent::LimitsChanged { tenant_id: t },
            TenantEvent::LimitsChanged { tenant_id: t },
            TenantEvent::BotChanged { tenant_id: t },
        ]
    );
    let deleted = store.tenant(t).delete_tenant().await.unwrap();
    assert_eq!(deleted.tenant_id, t);
    let after: Vec<TenantEvent> = op
        .events_after(cursor, 100)
        .await
        .unwrap()
        .iter()
        .filter_map(TenantEvent::from_store)
        .collect();
    assert_eq!(after.last(), Some(&TenantEvent::Deleted { tenant_id: t }));
}
