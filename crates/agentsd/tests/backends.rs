//! The Discord `/schedule` backend of one tenant over the real store and
//! scheduler.

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::sync::Arc;
use std::time::Duration;

use agents_channel_discord::{CommandContext, ScheduleCommands};
use agents_core::channel::{ConversationRef, SharedChannels};
use agents_core::testing::{FakeChannel, TEST_TENANT_ID, agent_spec};
use agents_core::{AgentId, AgentSpec, TenantId};
use agents_scheduler::{
    ScheduledRun, ScheduledRunner, Scheduler, SchedulerDeps, SchedulerSettings, SystemClock,
};
use agents_store::{Schedule, Store};
use agentsd::backends::ScheduleBackend;

fn id(s: &str) -> AgentId {
    AgentId::new(s).unwrap()
}

fn ctx(agent: &str) -> CommandContext {
    CommandContext {
        agent: id(agent),
        channel_id: "chan-1".into(),
        user_id: "admin-1".into(),
    }
}

/// Replies with the schedule's prompt.
struct EchoRunner;

#[async_trait::async_trait]
impl ScheduledRunner for EchoRunner {
    async fn run(&self, _agent: &AgentSpec, schedule: &Schedule) -> ScheduledRun {
        ScheduledRun {
            succeeded: true,
            text: schedule.prompt.clone(),
            detail: String::new(),
            conversation: None,
        }
    }

    async fn delivered(&self, _agent: &AgentSpec, _run: &ScheduledRun, _c: &ConversationRef) {}
}

async fn schedule_backend(agents: Vec<AgentSpec>) -> (ScheduleBackend, Scheduler) {
    let (backend, scheduler, _) = schedule_backend_with_store(agents).await;
    (backend, scheduler)
}

async fn schedule_backend_with_store(
    agents: Vec<AgentSpec>,
) -> (ScheduleBackend, Scheduler, Store) {
    let store = Store::open_in_memory().await.unwrap();
    agents_store::testing::register_test_agents(&store, &agents)
        .await
        .unwrap();
    // `/schedule add` delivers to the command's channel, which must be bound
    // to the agent: `chan-1` (see `ctx`) is bound to the first agent.
    store
        .tenant(agents[0].tenant_id)
        .bind_channel(FakeChannel::KIND, "chan-1", agents[0].key, "admin")
        .await
        .unwrap();
    let scheduler = Scheduler::new(SchedulerDeps {
        store: store.clone(),
        runner: Arc::new(EchoRunner),
        channels: Arc::new(SharedChannels::new(vec![Arc::new(FakeChannel::default())])),
        agents: Arc::new(agents_scheduler::StaticAgents::new(agents)),
        clock: Arc::new(SystemClock),
        gate: Arc::new(agents_scheduler::AllowAll),
        settings: SchedulerSettings {
            min_interval: Duration::from_secs(300),
            ..Default::default()
        },
    });
    let backend = ScheduleBackend::new(FakeChannel::KIND, scheduler.service(TEST_TENANT_ID));
    (backend, scheduler, store)
}

/// workspace-timezone D5: `/schedule add` without `tz` uses the workspace
/// time zone; a given `tz` wins; existing schedules keep theirs.
#[tokio::test]
async fn schedule_add_defaults_to_the_workspace_time_zone() {
    let (backend, scheduler, store) = schedule_backend_with_store(vec![agent_spec("a")]).await;
    backend
        .add(&ctx("a"), "0 9 * * *", None, "before")
        .await
        .unwrap();
    store
        .tenant(TEST_TENANT_ID)
        .set_timezone(Some("Asia/Taipei"))
        .await
        .unwrap();

    let added = backend
        .add(&ctx("a"), "0 9 * * *", None, "after")
        .await
        .unwrap();
    assert!(added.contains("09:00 (Asia/Taipei)"), "{added}");
    let given = backend
        .add(&ctx("a"), "0 9 * * *", Some("Europe/London"), "london")
        .await
        .unwrap();
    assert!(given.contains("09:00 (Europe/London)"), "{given}");

    let zones: Vec<(String, String)> = scheduler
        .service(TEST_TENANT_ID)
        .list(&id("a"))
        .await
        .unwrap()
        .into_iter()
        .map(|s| (s.prompt, s.timezone))
        .collect();
    for want in [
        ("before", "UTC"),
        ("after", "Asia/Taipei"),
        ("london", "Europe/London"),
    ] {
        assert!(
            zones.iter().any(|(p, z)| p == want.0 && z == want.1),
            "{want:?}: {zones:?}"
        );
    }
}

#[tokio::test]
async fn schedule_commands_report_ids_next_runs_and_errors() {
    let (backend, scheduler) = schedule_backend(vec![agent_spec("a"), agent_spec("b")]).await;

    let empty = backend.list(&ctx("a")).await.unwrap();
    assert!(empty.contains("no schedules"), "{empty}");

    // Default time zone is UTC.
    let added = backend
        .add(&ctx("a"), "0 9 * * *", None, "daily report")
        .await
        .unwrap();
    assert!(
        added.contains("Next run:") && added.contains("09:00 (UTC)"),
        "{added}"
    );
    let sid = scheduler
        .service(agents_core::testing::TEST_TENANT_ID)
        .list(&id("a"))
        .await
        .unwrap()[0]
        .id;
    assert!(added.contains(&sid.to_string()), "{added}");
    assert!(
        added.contains("fake:chan-1"),
        "result channel is the command's channel: {added}"
    );

    let tz = backend
        .add(&ctx("a"), "30 8 * * 1-5", Some("Asia/Taipei"), "standup")
        .await
        .unwrap();
    assert!(
        tz.contains("08:30 (Asia/Taipei)"),
        "next run in the schedule's zone: {tz}"
    );

    let list = backend.list(&ctx("a")).await.unwrap();
    assert!(
        list.contains(&sid.to_string()) && list.contains("daily report"),
        "{list}"
    );
    assert!(
        list.contains("active") && list.contains("Asia/Taipei"),
        "{list}"
    );

    let err = backend
        .add(&ctx("a"), "* * * * *", None, "too often")
        .await
        .unwrap_err();
    assert!(
        err.contains("too often") || err.contains("minimum interval"),
        "{err}"
    );
    let err = backend
        .add(&ctx("a"), "0 9 * * *", Some("Mars/Base"), "x")
        .await
        .unwrap_err();
    assert!(err.contains("Mars/Base"), "{err}");
    let err = backend.add(&ctx("a"), "nope", None, "x").await.unwrap_err();
    assert!(err.to_lowercase().contains("cron"), "{err}");

    let paused = backend.pause(&ctx("a"), &sid.to_string()).await.unwrap();
    assert!(paused.contains("Paused"), "{paused}");
    assert!(backend.list(&ctx("a")).await.unwrap().contains("paused"));
    let resumed = backend.resume(&ctx("a"), &sid.to_string()).await.unwrap();
    assert!(resumed.contains("Next run:"), "{resumed}");

    // Agent B cannot see or touch agent A's schedule.
    let err = backend
        .pause(&ctx("b"), &sid.to_string())
        .await
        .unwrap_err();
    assert!(err.contains("not found"), "{err}");
    assert!(
        backend
            .list(&ctx("b"))
            .await
            .unwrap()
            .contains("no schedules")
    );
    let err = backend.delete(&ctx("a"), "not-an-id").await.unwrap_err();
    assert!(err.contains("not found"), "{err}");

    let deleted = backend.delete(&ctx("a"), &sid.to_string()).await.unwrap();
    assert!(deleted.contains("Deleted"), "{deleted}");
}

#[tokio::test]
async fn schedule_commands_only_reach_their_own_tenants_agents() {
    // Same slug in another tenant: invisible to the test tenant's backend.
    let mut foreign = agent_spec("c");
    foreign.tenant_id = TenantId::random();
    foreign.key = agents_core::AgentKey::derive(foreign.tenant_id, &foreign.id);
    let (backend, scheduler) = schedule_backend(vec![agent_spec("a"), foreign.clone()]).await;
    let err = backend
        .add(&ctx("c"), "0 9 * * *", None, "x")
        .await
        .unwrap_err();
    assert!(err.contains("c"), "{err}");
    assert!(
        scheduler
            .service(foreign.tenant_id)
            .list(&id("c"))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn manual_run_is_started_and_delivered() {
    let (backend, scheduler) = schedule_backend(vec![agent_spec("a")]).await;
    backend
        .add(&ctx("a"), "0 9 * * *", None, "hello")
        .await
        .unwrap();
    let sid = scheduler
        .service(agents_core::testing::TEST_TENANT_ID)
        .list(&id("a"))
        .await
        .unwrap()[0]
        .id;
    let started = backend.run(&ctx("a"), &sid.to_string()).await.unwrap();
    assert!(started.contains("Started"), "{started}");
    scheduler.wait_idle().await;
}
