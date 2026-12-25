//! The pre-fire gate: suspended tenants do not fire, quota skips are
//! recorded, and catch-up after a resume follows the usual window rule.

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration as StdDuration;

use agents_core::testing::{FakeChannel, agent_spec};
use agents_core::{AgentKey, AgentSpec, TenantId};
use agents_scheduler::{
    GateDecision, ManualClock, NewScheduleRequest, RunGate, ScheduleError, Scheduler,
    SchedulerDeps, SchedulerSettings, SkipReason,
};
use agents_store::{RunStatus, ScheduleId, Store};
use async_trait::async_trait;
use chrono::{DateTime, Duration, TimeZone, Utc};
use common::FakeRunner;

/// Per-tenant decisions; tenants without an entry may run.
#[derive(Default)]
struct TestGate(Mutex<HashMap<TenantId, SkipReason>>);

impl TestGate {
    fn set(&self, tenant: TenantId, reason: SkipReason) {
        self.0.lock().unwrap().insert(tenant, reason);
    }

    fn clear(&self, tenant: TenantId) {
        self.0.lock().unwrap().remove(&tenant);
    }
}

#[async_trait]
impl RunGate for TestGate {
    async fn check(&self, tenant: TenantId, _agent: AgentKey) -> GateDecision {
        match self.0.lock().unwrap().get(&tenant) {
            Some(reason) => GateDecision::Skip(*reason),
            None => GateDecision::Run,
        }
    }
}

struct H {
    store: Store,
    runner: Arc<FakeRunner>,
    clock: Arc<ManualClock>,
    gate: Arc<TestGate>,
    scheduler: Scheduler,
    a: AgentSpec,
    b: AgentSpec,
}

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 10, 30, 0).unwrap()
}

/// Agent `name` in a fresh tenant.
fn agent_in_new_tenant(name: &str) -> AgentSpec {
    let mut spec = agent_spec(name);
    spec.tenant_id = TenantId::random();
    spec.key = AgentKey::derive(spec.tenant_id, &spec.id);
    spec
}

async fn harness() -> H {
    let a = agent_in_new_tenant("agent-a");
    let b = agent_in_new_tenant("agent-b");
    let agents = vec![a.clone(), b.clone()];
    let store = Store::open_in_memory().await.unwrap();
    agents_store::testing::register_test_agents(&store, &agents)
        .await
        .unwrap();
    // Results may only go to channels bound to the agent.
    for agent in &agents {
        store
            .tenant(agent.tenant_id)
            .bind_channel(FakeChannel::KIND, "chan-1", agent.key, "admin")
            .await
            .unwrap();
    }
    let runner = Arc::new(FakeRunner::default());
    let clock = Arc::new(ManualClock::new(t0()));
    let gate = Arc::new(TestGate::default());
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
    /// A schedule firing every ten minutes.
    async fn add(&self, agent: &AgentSpec) -> ScheduleId {
        self.add_cron(agent, "*/10 * * * *").await
    }

    async fn add_cron(&self, agent: &AgentSpec, cron: &str) -> ScheduleId {
        self.scheduler
            .service(agent.tenant_id)
            .add(
                &agent.id,
                NewScheduleRequest {
                    channel_kind: FakeChannel::KIND.into(),
                    channel_key: "chan-1".into(),
                    cron: cron.into(),
                    timezone: "UTC".into(),
                    prompt: "ping".into(),
                    created_by: "admin".into(),
                },
            )
            .await
            .unwrap()
            .id
    }

    async fn next_run_at(&self, agent: &AgentSpec, id: ScheduleId) -> DateTime<Utc> {
        self.store
            .tenant(agent.tenant_id)
            .schedule(agent.key, id)
            .await
            .unwrap()
            .unwrap()
            .next_run_at
    }

    async fn runs(&self, agent: &AgentSpec, id: ScheduleId) -> Vec<agents_store::ScheduleRun> {
        self.store
            .tenant(agent.tenant_id)
            .list_runs(agent.key, id, 100)
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn suspended_tenant_does_not_fire_and_others_are_unaffected() {
    let h = harness().await;
    let sa = h.add(&h.a).await;
    let sb = h.add(&h.b).await;
    let first = h.next_run_at(&h.a, sa).await;
    h.gate.set(h.a.tenant_id, SkipReason::Suspended);

    h.clock.set(first + Duration::minutes(1));
    let report = h.scheduler.tick().await.unwrap();
    h.scheduler.wait_idle().await;

    assert_eq!(report.started, 1);
    assert_eq!(h.runner.executed_agents(), vec![h.b.id.clone()]);
    // Nothing recorded and nothing advanced for the suspended tenant.
    assert!(h.runs(&h.a, sa).await.is_empty());
    assert_eq!(h.next_run_at(&h.a, sa).await, first);
    assert_eq!(h.runs(&h.b, sb).await.len(), 1);

    // Still nothing on later ticks while suspended.
    h.clock.set(first + Duration::minutes(25));
    h.scheduler.tick().await.unwrap();
    h.scheduler.wait_idle().await;
    assert!(h.runs(&h.a, sa).await.is_empty());
}

#[tokio::test]
async fn resume_within_catch_up_window_runs_once() {
    let h = harness().await;
    let id = h.add(&h.a).await;
    let first = h.next_run_at(&h.a, id).await; // 10:40
    h.gate.set(h.a.tenant_id, SkipReason::Suspended);

    h.clock.set(first + Duration::minutes(20)); // 11:00
    h.scheduler.tick().await.unwrap();
    assert!(h.runs(&h.a, id).await.is_empty());

    h.gate.clear(h.a.tenant_id);
    h.clock.set(first + Duration::minutes(25)); // 11:05, last miss 11:00
    let report = h.scheduler.tick().await.unwrap();
    h.scheduler.wait_idle().await;

    // One run, not one per missed fire time; cadence resumes afterwards.
    assert_eq!(report.started, 1);
    assert_eq!(h.runs(&h.a, id).await.len(), 1);
    assert_eq!(
        h.next_run_at(&h.a, id).await,
        first + Duration::minutes(30) // 11:10
    );
}

#[tokio::test]
async fn resume_after_the_catch_up_window_does_not_run() {
    let h = harness().await;
    // Daily at 12:00; first fire time is 2026-01-01 12:00.
    let id = h.add_cron(&h.a, "0 12 * * *").await;
    let first = h.next_run_at(&h.a, id).await;
    h.gate.set(h.a.tenant_id, SkipReason::Suspended);
    h.clock.set(first + Duration::hours(2));
    h.scheduler.tick().await.unwrap();
    assert_eq!(h.next_run_at(&h.a, id).await, first);

    // Resumed the next morning: the only missed fire time is 20h old.
    h.gate.clear(h.a.tenant_id);
    h.clock.set(first + Duration::hours(20));
    let report = h.scheduler.tick().await.unwrap();
    h.scheduler.wait_idle().await;

    assert_eq!(report.started, 0);
    assert!(h.runner.executed_agents().is_empty());
    assert!(h.runs(&h.a, id).await.is_empty());
    // The cadence is restored.
    assert_eq!(h.next_run_at(&h.a, id).await, first + Duration::days(1));
}

#[tokio::test]
async fn startup_after_resume_follows_the_same_rule() {
    let h = harness().await;
    let id = h.add(&h.a).await;
    let first = h.next_run_at(&h.a, id).await;
    h.gate.set(h.a.tenant_id, SkipReason::Suspended);
    h.clock.set(first + Duration::minutes(20));
    h.scheduler.startup().await.unwrap();
    assert!(h.runs(&h.a, id).await.is_empty());
    assert_eq!(h.next_run_at(&h.a, id).await, first);

    h.gate.clear(h.a.tenant_id);
    let report = h.scheduler.startup().await.unwrap();
    h.scheduler.wait_idle().await;
    assert_eq!(report.caught_up, 1);
}

#[tokio::test]
async fn quota_exhausted_records_a_skipped_run_and_advances() {
    let h = harness().await;
    let id = h.add(&h.a).await;
    let first = h.next_run_at(&h.a, id).await;
    h.gate.set(h.a.tenant_id, SkipReason::Quota);

    h.clock.set(first + Duration::seconds(5));
    let report = h.scheduler.tick().await.unwrap();
    h.scheduler.wait_idle().await;

    assert_eq!(report.started, 0);
    assert_eq!(report.skipped, 1);
    assert!(h.runner.executed_agents().is_empty());
    let runs = h.runs(&h.a, id).await;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, RunStatus::Skipped);
    assert_eq!(runs[0].detail, "quota");
    assert_eq!(runs[0].tenant_id, h.a.tenant_id);
    assert_eq!(h.next_run_at(&h.a, id).await, first + Duration::minutes(10));

    // Not skipped again until the next fire time.
    h.scheduler.tick().await.unwrap();
    assert_eq!(h.runs(&h.a, id).await.len(), 1);
}

#[tokio::test]
async fn disabled_or_missing_agent_decisions_leave_the_schedule_untouched() {
    for reason in [SkipReason::AgentMissing, SkipReason::AgentDisabled] {
        let h = harness().await;
        let id = h.add(&h.a).await;
        let first = h.next_run_at(&h.a, id).await;
        h.gate.set(h.a.tenant_id, reason);
        h.clock.set(first + Duration::minutes(1));
        h.scheduler.tick().await.unwrap();
        assert!(h.runs(&h.a, id).await.is_empty());
        assert_eq!(h.next_run_at(&h.a, id).await, first);
    }
}

#[tokio::test]
async fn manual_run_is_blocked_by_the_gate() {
    let h = harness().await;
    let id = h.add(&h.a).await;
    h.gate.set(h.a.tenant_id, SkipReason::Suspended);
    let err = h
        .scheduler
        .service(h.a.tenant_id)
        .run_now(&h.a.id, id)
        .await
        .unwrap_err();
    assert!(matches!(err, ScheduleError::Blocked(SkipReason::Suspended)));
    assert!(h.runner.executed_agents().is_empty());
}
