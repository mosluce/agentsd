//! Black-box acceptance tests (multi-tenancy wave 2, track D): scheduler
//! tenant scoping, gate behaviour and cross-tenant isolation.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration as StdDuration;

use agents_core::channel::ConversationRef;
use agents_core::testing::{FakeChannel, agent_spec};
use agents_core::{AgentKey, AgentSpec, TenantId};
use agents_scheduler::{
    GateDecision, ManualClock, NewScheduleRequest, RunGate, ScheduleError, ScheduledRun,
    ScheduledRunner, Scheduler, SchedulerDeps, SchedulerSettings, SkipReason,
};
use agents_store::{NewSchedule, RunStatus, Schedule, ScheduleId, Store};
use async_trait::async_trait;
use chrono::{DateTime, Duration, TimeZone, Utc};

#[derive(Default)]
struct Runner {
    /// (tenant, agent key, schedule id) of every execution.
    executed: Mutex<Vec<(TenantId, AgentKey, ScheduleId)>>,
}

#[async_trait]
impl ScheduledRunner for Runner {
    async fn run(&self, agent: &AgentSpec, schedule: &Schedule) -> ScheduledRun {
        self.executed
            .lock()
            .unwrap()
            .push((agent.tenant_id, agent.key, schedule.id));
        ScheduledRun {
            succeeded: true,
            text: "ok".into(),
            detail: String::new(),
            conversation: None,
        }
    }
    async fn delivered(&self, _: &AgentSpec, _: &ScheduledRun, _: &ConversationRef) {}
}

#[derive(Default)]
struct Gate {
    decisions: Mutex<HashMap<TenantId, SkipReason>>,
    calls: Mutex<Vec<(TenantId, AgentKey)>>,
}

#[async_trait]
impl RunGate for Gate {
    async fn check(&self, tenant: TenantId, agent: AgentKey) -> GateDecision {
        self.calls.lock().unwrap().push((tenant, agent));
        match self.decisions.lock().unwrap().get(&tenant) {
            Some(r) => GateDecision::Skip(*r),
            None => GateDecision::Run,
        }
    }
}

struct H {
    store: Store,
    runner: Arc<Runner>,
    clock: Arc<ManualClock>,
    gate: Arc<Gate>,
    scheduler: Scheduler,
    /// Same slug, different tenants.
    a: AgentSpec,
    b: AgentSpec,
}

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 10, 30, 0).unwrap()
}

fn in_new_tenant(slug: &str) -> AgentSpec {
    let mut s = agent_spec(slug);
    s.tenant_id = TenantId::random();
    s.key = AgentKey::derive(s.tenant_id, &s.id);
    s
}

async fn harness(slug_a: &str, slug_b: &str) -> H {
    let a = in_new_tenant(slug_a);
    let b = in_new_tenant(slug_b);
    let agents = vec![a.clone(), b.clone()];
    let store = Store::open_in_memory().await.unwrap();
    agents_store::testing::register_test_agents(&store, &agents)
        .await
        .unwrap();
    // Results may only go to channels bound to the agent.
    for agent in &agents {
        store
            .tenant(agent.tenant_id)
            .bind_channel(FakeChannel::KIND, "c", agent.key, "admin")
            .await
            .unwrap();
    }
    let runner = Arc::new(Runner::default());
    let clock = Arc::new(ManualClock::new(t0()));
    let gate = Arc::new(Gate::default());
    let scheduler = Scheduler::new(SchedulerDeps {
        store: store.clone(),
        runner: runner.clone(),
        channels: Arc::new(agents_core::channel::SharedChannels::new(vec![Arc::new(
            FakeChannel::default(),
        )])),
        agents: Arc::new(agents_scheduler::StaticAgents::new(agents.clone())),
        clock: clock.clone(),
        gate: gate.clone(),
        settings: SchedulerSettings {
            tick_interval: StdDuration::from_secs(15),
            min_interval: StdDuration::from_secs(300),
            catch_up_window: StdDuration::from_secs(3600),
            run_timeout: StdDuration::from_secs(5),
        },
    });
    H {
        store,
        runner,
        clock,
        gate,
        scheduler,
        a,
        b,
    }
}

impl H {
    /// Inserts a schedule straight through the tenant's store (so agents
    /// with identical slugs can be targeted unambiguously).
    async fn add(&self, agent: &AgentSpec, next: DateTime<Utc>) -> ScheduleId {
        self.store
            .tenant(agent.tenant_id)
            .create_schedule(
                agent.key,
                NewSchedule {
                    cron: "*/10 * * * *".into(),
                    timezone: "UTC".into(),
                    prompt: "ping".into(),
                    channel_kind: FakeChannel::KIND.into(),
                    channel_key: "chan".into(),
                    next_run_at: next,
                    created_by: "t".into(),
                },
            )
            .await
            .unwrap()
            .id
    }

    async fn runs(&self, agent: &AgentSpec, id: ScheduleId) -> Vec<agents_store::ScheduleRun> {
        self.store
            .tenant(agent.tenant_id)
            .list_runs(agent.key, id, 100)
            .await
            .unwrap()
    }

    async fn next(&self, agent: &AgentSpec, id: ScheduleId) -> DateTime<Utc> {
        self.store
            .tenant(agent.tenant_id)
            .schedule(agent.key, id)
            .await
            .unwrap()
            .unwrap()
            .next_run_at
    }

    fn suspend(&self, t: TenantId, r: SkipReason) {
        self.gate.decisions.lock().unwrap().insert(t, r);
    }

    fn lift(&self, t: TenantId) {
        self.gate.decisions.lock().unwrap().remove(&t);
    }
}

#[tokio::test]
async fn same_slug_in_two_tenants_fires_each_with_its_own_tenant_and_key() {
    let h = harness("worker", "worker").await;
    assert_eq!(h.a.id, h.b.id);
    assert_ne!(h.a.key, h.b.key);
    let sa = h.add(&h.a, t0() + Duration::minutes(1)).await;
    let sb = h.add(&h.b, t0() + Duration::minutes(1)).await;
    h.clock.set(t0() + Duration::minutes(2));
    let report = h.scheduler.tick().await.unwrap();
    h.scheduler.wait_idle().await;
    assert_eq!(report.started, 2);

    let mut ex = h.runner.executed.lock().unwrap().clone();
    ex.sort_by_key(|e| e.0.to_string());
    let mut want = vec![(h.a.tenant_id, h.a.key, sa), (h.b.tenant_id, h.b.key, sb)];
    want.sort_by_key(|e| e.0.to_string());
    assert_eq!(ex, want);
    // Gate was consulted with matching (tenant, key) pairs only.
    for (t, k) in h.gate.calls.lock().unwrap().iter() {
        assert!(
            (*t == h.a.tenant_id && *k == h.a.key) || (*t == h.b.tenant_id && *k == h.b.key),
            "gate called with a mismatched pair"
        );
    }
    // Run records carry the right tenant and are not visible cross-tenant.
    let ra = h.runs(&h.a, sa).await;
    assert_eq!(ra.len(), 1);
    assert_eq!(ra[0].tenant_id, h.a.tenant_id);
    assert_eq!(ra[0].status, RunStatus::Succeeded);
    let cross = h
        .store
        .tenant(h.b.tenant_id)
        .list_runs(h.b.key, sa, 100)
        .await
        .unwrap();
    assert!(cross.is_empty());
}

#[tokio::test]
async fn suspending_one_tenant_does_not_stop_the_same_slug_in_another() {
    let h = harness("worker", "worker").await;
    let sa = h.add(&h.a, t0() + Duration::minutes(1)).await;
    let sb = h.add(&h.b, t0() + Duration::minutes(1)).await;
    h.suspend(h.a.tenant_id, SkipReason::Suspended);
    h.clock.set(t0() + Duration::minutes(2));
    h.scheduler.tick().await.unwrap();
    h.scheduler.wait_idle().await;
    assert!(h.runs(&h.a, sa).await.is_empty());
    assert_eq!(h.runs(&h.b, sb).await.len(), 1);
    assert_eq!(h.next(&h.a, sa).await, t0() + Duration::minutes(1));
}

#[tokio::test]
async fn quota_skip_is_per_tenant_and_records_tenant_id() {
    let h = harness("worker", "worker").await;
    let sa = h.add(&h.a, t0() + Duration::minutes(1)).await;
    let sb = h.add(&h.b, t0() + Duration::minutes(1)).await;
    h.suspend(h.b.tenant_id, SkipReason::Quota);
    h.clock.set(t0() + Duration::minutes(2));
    let report = h.scheduler.tick().await.unwrap();
    h.scheduler.wait_idle().await;
    assert_eq!((report.started, report.skipped), (1, 1));
    let rb = h.runs(&h.b, sb).await;
    assert_eq!(rb.len(), 1);
    assert_eq!(rb[0].status, RunStatus::Skipped);
    assert_eq!(rb[0].detail, "quota");
    assert_eq!(rb[0].tenant_id, h.b.tenant_id);
    assert_eq!(rb[0].agent_key, h.b.key);
    assert_eq!(h.runs(&h.a, sa).await[0].status, RunStatus::Succeeded);
    // Fire time consumed.
    assert!(h.next(&h.b, sb).await > t0() + Duration::minutes(2));
}

#[tokio::test]
async fn quota_skip_at_startup_is_recorded_and_not_caught_up_after_recovery() {
    let h = harness("a-agent", "b-agent").await;
    let id = h.add(&h.a, t0() - Duration::minutes(5)).await;
    h.suspend(h.a.tenant_id, SkipReason::Quota);
    let r = h.scheduler.startup().await.unwrap();
    h.scheduler.wait_idle().await;
    assert_eq!(r.caught_up, 0);
    let runs = h.runs(&h.a, id).await;
    assert_eq!(runs.len(), 1);
    assert_eq!(
        (runs[0].status, runs[0].detail.as_str()),
        (RunStatus::Skipped, "quota")
    );
    assert!(h.runner.executed.lock().unwrap().is_empty());

    // Quota restored: the consumed fire time is not run retroactively, the
    // next one is.
    h.lift(h.a.tenant_id);
    h.scheduler.tick().await.unwrap();
    h.scheduler.wait_idle().await;
    assert!(h.runner.executed.lock().unwrap().is_empty());
    h.clock.set(t0() + Duration::minutes(11));
    h.scheduler.tick().await.unwrap();
    h.scheduler.wait_idle().await;
    assert_eq!(h.runner.executed.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn long_suspension_yields_at_most_one_catch_up_run() {
    let h = harness("a-agent", "b-agent").await;
    let id = h.add(&h.a, t0() + Duration::minutes(1)).await;
    h.suspend(h.a.tenant_id, SkipReason::Suspended);
    for m in [5, 30, 90, 200] {
        h.clock.set(t0() + Duration::minutes(m));
        h.scheduler.tick().await.unwrap();
    }
    assert!(h.runs(&h.a, id).await.is_empty());
    h.lift(h.a.tenant_id);
    h.clock.set(t0() + Duration::minutes(204));
    h.scheduler.tick().await.unwrap();
    h.scheduler.wait_idle().await;
    h.scheduler.tick().await.unwrap();
    h.scheduler.wait_idle().await;
    assert_eq!(h.runs(&h.a, id).await.len(), 1);
}

#[tokio::test]
async fn foreign_schedule_ids_are_not_found_through_another_tenants_agent() {
    let h = harness("a-agent", "b-agent").await;
    let sb = h.add(&h.b, t0() + Duration::minutes(30)).await;
    let svc = h.scheduler.service(h.a.tenant_id);
    // Another tenant's service does not even see agent A.
    assert!(matches!(
        h.scheduler.service(h.b.tenant_id).pause(&h.a.id, sb).await,
        Err(ScheduleError::UnknownAgent(_))
    ));
    assert!(matches!(
        svc.pause(&h.a.id, sb).await,
        Err(ScheduleError::NotFound)
    ));
    assert!(matches!(
        svc.delete(&h.a.id, sb).await,
        Err(ScheduleError::NotFound)
    ));
    assert!(matches!(
        svc.resume(&h.a.id, sb).await,
        Err(ScheduleError::NotFound)
    ));
    assert!(matches!(
        svc.run_now(&h.a.id, sb).await,
        Err(ScheduleError::NotFound)
    ));
    assert!(svc.list(&h.a.id).await.unwrap().is_empty());
    assert!(h.runner.executed.lock().unwrap().is_empty());
    // B's schedule is untouched.
    let s = h
        .store
        .tenant(h.b.tenant_id)
        .schedule(h.b.key, sb)
        .await
        .unwrap()
        .unwrap();
    assert!(!s.paused);
}

#[tokio::test]
async fn manual_run_is_blocked_by_quota_without_a_record() {
    let h = harness("a-agent", "b-agent").await;
    let id = h.add(&h.a, t0() + Duration::minutes(30)).await;
    h.suspend(h.a.tenant_id, SkipReason::Quota);
    let err = h
        .scheduler
        .service(h.a.tenant_id)
        .run_now(&h.a.id, id)
        .await
        .unwrap_err();
    assert!(matches!(err, ScheduleError::Blocked(SkipReason::Quota)));
    assert!(h.runs(&h.a, id).await.is_empty());
    // Gate was asked about the right tenant.
    assert_eq!(
        h.gate.calls.lock().unwrap().last().copied(),
        Some((h.a.tenant_id, h.a.key))
    );
}

#[tokio::test]
async fn service_created_schedule_lands_in_the_agents_own_tenant() {
    let h = harness("a-agent", "b-agent").await;
    // Tenant A's service cannot create schedules for B's agent.
    assert!(
        h.scheduler
            .service(h.a.tenant_id)
            .add(
                &h.b.id,
                NewScheduleRequest {
                    channel_kind: FakeChannel::KIND.into(),
                    channel_key: "c".into(),
                    cron: "0 * * * *".into(),
                    timezone: "UTC".into(),
                    prompt: "p".into(),
                    created_by: "u".into(),
                },
            )
            .await
            .is_err()
    );
    let created = h
        .scheduler
        .service(h.b.tenant_id)
        .add(
            &h.b.id,
            NewScheduleRequest {
                channel_kind: FakeChannel::KIND.into(),
                channel_key: "c".into(),
                cron: "0 * * * *".into(),
                timezone: "UTC".into(),
                prompt: "p".into(),
                created_by: "u".into(),
            },
        )
        .await
        .unwrap();
    assert!(
        h.store
            .tenant(h.b.tenant_id)
            .schedule(h.b.key, created.id)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        h.store
            .tenant(h.a.tenant_id)
            .schedule(h.a.key, created.id)
            .await
            .unwrap()
            .is_none()
    );
}
