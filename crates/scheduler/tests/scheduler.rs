//! Scheduler behaviour with an in-memory store, fake adapters and a fixed clock.

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::sync::Arc;
use std::time::Duration as StdDuration;

use agents_core::channel::{OutboundMessage, OutboundTarget};
use agents_core::testing::{FakeChannel, agent_spec};
use agents_core::{AgentId, AgentSpec};
use agents_scheduler::{
    ManualClock, NewScheduleRequest, ScheduleError, ScheduleService, ScheduleStatus, Scheduler,
    SchedulerDeps, SchedulerSettings,
};
use agents_store::{RunStatus, ScheduleId, Store};
use chrono::{DateTime, TimeZone, Utc};
use common::FakeRunner;

struct Harness {
    store: Store,
    runner: Arc<FakeRunner>,
    channel: Arc<FakeChannel>,
    clock: Arc<ManualClock>,
    scheduler: Scheduler,
    service: ScheduleService,
}

fn a() -> AgentId {
    AgentId::new("agent-a").unwrap()
}

fn b() -> AgentId {
    AgentId::new("agent-b").unwrap()
}

fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap()
}

/// Thursday 2026-01-01 10:30 UTC.
fn t0() -> DateTime<Utc> {
    utc(2026, 1, 1, 10, 30)
}

fn settings() -> SchedulerSettings {
    SchedulerSettings {
        tick_interval: StdDuration::from_secs(15),
        min_interval: StdDuration::from_secs(300),
        catch_up_window: StdDuration::from_secs(3600),
        run_timeout: StdDuration::from_secs(5),
    }
}

async fn harness_with(
    agents: Vec<AgentSpec>,
    settings: SchedulerSettings,
    store: Option<Store>,
    runner: FakeRunner,
) -> Harness {
    let store = match store {
        Some(s) => s,
        None => Store::open_in_memory().await.unwrap(),
    };
    agents_store::testing::register_test_agents(&store, &agents)
        .await
        .unwrap();
    // Results may only go to channels bound to the agent.
    for agent in &agents {
        store
            .tenant(agent.tenant_id)
            .bind_channel(
                FakeChannel::KIND,
                &channel_of(&agent.id),
                agent.key,
                "admin",
            )
            .await
            .unwrap();
    }
    let runner = Arc::new(runner);
    let channel = Arc::new(FakeChannel::default());
    let clock = Arc::new(ManualClock::new(t0()));
    let scheduler = Scheduler::new(SchedulerDeps {
        store: store.clone(),
        runner: runner.clone(),
        channels: Arc::new(agents_core::channel::SharedChannels::new(vec![
            channel.clone(),
        ])),
        agents: Arc::new(agents_scheduler::StaticAgents::new(agents.clone())),
        clock: clock.clone(),
        gate: Arc::new(agents_scheduler::AllowAll),
        settings,
    });
    let service = scheduler.service(agents_core::testing::TEST_TENANT_ID);
    Harness {
        store,
        runner,
        channel,
        clock,
        scheduler,
        service,
    }
}

async fn harness() -> Harness {
    harness_with(
        vec![agent_spec("agent-a"), agent_spec("agent-b")],
        settings(),
        None,
        FakeRunner::default(),
    )
    .await
}

fn request(cron: &str, tz: &str, prompt: &str) -> NewScheduleRequest {
    NewScheduleRequest {
        channel_kind: FakeChannel::KIND.into(),
        channel_key: "chan-1".into(),
        cron: cron.into(),
        timezone: tz.into(),
        prompt: prompt.into(),
        created_by: "admin".into(),
    }
}

/// The channel bound to `agent`: `chan-1` for `agent-a`.
fn channel_of(agent: &AgentId) -> String {
    match agent.as_str() {
        "agent-a" => "chan-1".to_owned(),
        other => format!("chan-{other}"),
    }
}

impl Harness {
    async fn add(&self, agent: &AgentId, cron: &str) -> ScheduleId {
        self.service
            .add(
                agent,
                NewScheduleRequest {
                    channel_key: channel_of(agent),
                    ..request(cron, "UTC", "summarize yesterday")
                },
            )
            .await
            .unwrap()
            .id
    }

    async fn next_run_at(&self, agent: &AgentId, id: ScheduleId) -> DateTime<Utc> {
        self.store
            .schedule(agent, id)
            .await
            .unwrap()
            .unwrap()
            .next_run_at
    }

    fn sent(&self) -> Vec<(OutboundTarget, OutboundMessage)> {
        self.channel.sent.lock().unwrap().clone()
    }

    async fn runs(&self, agent: &AgentId, id: ScheduleId) -> Vec<agents_store::ScheduleRun> {
        self.store.list_runs(agent, id, 100).await.unwrap()
    }
}

// ---------------------------------------------------------------- 11.1 add

#[tokio::test]
async fn add_valid_schedule_returns_next_run_in_its_time_zone() {
    let h = harness().await;
    let created = h
        .service
        .add(
            &a(),
            request("0 9 * * 1-5", "Asia/Taipei", "整理昨天的待辦"),
        )
        .await
        .unwrap();
    // 2026-01-01 10:30 UTC is Thursday 18:30 in Taipei → Friday 09:00 Taipei.
    assert_eq!(
        created.next_run_at.to_rfc3339(),
        "2026-01-02T09:00:00+08:00"
    );
    let stored = h.store.schedule(&a(), created.id).await.unwrap().unwrap();
    assert_eq!(stored.next_run_at, utc(2026, 1, 2, 1, 0));
    assert_eq!(stored.timezone, "Asia/Taipei");
    assert_eq!(stored.channel_key, "chan-1");
    assert!(!stored.paused);
}

#[tokio::test]
async fn add_rejects_invalid_cron() {
    let h = harness().await;
    for cron in ["not a cron", "0 9 * *", "0 25 * * *", "0 0 9 * * 1-5"] {
        let err = h
            .service
            .add(&a(), request(cron, "UTC", "p"))
            .await
            .unwrap_err();
        assert!(
            matches!(err, ScheduleError::InvalidCron { .. }),
            "{cron}: {err}"
        );
        assert!(err.to_string().contains(cron), "{err}");
    }
    assert!(h.store.list_schedules(&a()).await.unwrap().is_empty());
}

#[tokio::test]
async fn add_rejects_unknown_time_zone() {
    let h = harness().await;
    let err = h
        .service
        .add(&a(), request("0 9 * * *", "Asia/Taipeii", "p"))
        .await
        .unwrap_err();
    assert!(matches!(err, ScheduleError::UnknownTimeZone(ref tz) if tz == "Asia/Taipeii"));
    assert!(h.store.list_schedules(&a()).await.unwrap().is_empty());
}

#[tokio::test]
async fn add_rejects_too_short_interval_and_names_the_minimum() {
    let h = harness().await;
    let err = h
        .service
        .add(&a(), request("*/1 * * * *", "UTC", "p"))
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        ScheduleError::IntervalTooShort {
            min_secs: 300,
            actual_secs: 60
        }
    ));
    assert!(err.to_string().contains("5m"), "{err}");
    // Exactly the minimum is allowed.
    h.service
        .add(&a(), request("*/5 * * * *", "UTC", "p"))
        .await
        .unwrap();
}

#[tokio::test]
async fn add_rejects_cron_that_never_fires_and_empty_prompt() {
    let h = harness().await;
    assert!(matches!(
        h.service.add(&a(), request("0 0 30 2 *", "UTC", "p")).await,
        Err(ScheduleError::NeverFires(_) | ScheduleError::InvalidCron { .. })
    ));
    assert!(matches!(
        h.service.add(&a(), request("0 9 * * *", "UTC", "  ")).await,
        Err(ScheduleError::EmptyPrompt)
    ));
}

// ------------------------------------------------------- 11.5 management

#[tokio::test]
async fn list_only_shows_the_agents_own_schedules() {
    let h = harness().await;
    let sa = h.add(&a(), "0 9 * * *").await;
    let sb = h.add(&b(), "0 10 * * *").await;

    let list = h.service.list(&a()).await.unwrap();
    assert_eq!(list.len(), 1);
    let info = &list[0];
    assert_eq!(info.id, sa);
    assert_eq!(info.cron, "0 9 * * *");
    assert_eq!(info.timezone, "UTC");
    assert_eq!(info.status, ScheduleStatus::Active);
    assert_eq!(info.next_run_at.with_timezone(&Utc), utc(2026, 1, 2, 9, 0));

    let list_b = h.service.list(&b()).await.unwrap();
    assert_eq!(list_b.iter().map(|s| s.id).collect::<Vec<_>>(), [sb]);
}

#[tokio::test]
async fn operations_on_another_agents_schedule_are_not_found_and_change_nothing() {
    let h = harness().await;
    let sb = h.add(&b(), "0 10 * * *").await;
    let before = h.store.schedule(&b(), sb).await.unwrap().unwrap();

    assert!(matches!(
        h.service.pause(&a(), sb).await,
        Err(ScheduleError::NotFound)
    ));
    assert!(matches!(
        h.service.resume(&a(), sb).await,
        Err(ScheduleError::NotFound)
    ));
    assert!(matches!(
        h.service.run_now(&a(), sb).await,
        Err(ScheduleError::NotFound)
    ));
    assert!(matches!(
        h.service.delete(&a(), sb).await,
        Err(ScheduleError::NotFound)
    ));

    h.scheduler.wait_idle().await;
    assert_eq!(
        h.store.schedule(&b(), sb).await.unwrap(),
        Some(before),
        "agent B's schedule must be untouched"
    );
    assert!(h.runs(&b(), sb).await.is_empty());
    assert!(h.sent().is_empty());
}

#[tokio::test]
async fn malformed_id_is_not_found() {
    assert!(matches!(
        ScheduleService::parse_id("nope"),
        Err(ScheduleError::NotFound)
    ));
    let id = uuid::Uuid::new_v4();
    assert_eq!(
        ScheduleService::parse_id(&format!(" {id} ")).unwrap(),
        ScheduleId(id)
    );
}

#[tokio::test]
async fn pause_resume_and_delete() {
    let h = harness().await;
    let id = h.add(&a(), "0 * * * *").await;
    assert_eq!(h.next_run_at(&a(), id).await, utc(2026, 1, 1, 11, 0));

    h.service.pause(&a(), id).await.unwrap();
    assert_eq!(
        h.service.list(&a()).await.unwrap()[0].status,
        ScheduleStatus::Paused
    );
    // Paused schedules do not fire.
    h.clock.set(utc(2026, 1, 1, 13, 5));
    assert_eq!(h.scheduler.tick().await.unwrap().started, 0);

    // Resume recomputes the next run from now; missed runs are not executed.
    let next = h.service.resume(&a(), id).await.unwrap();
    assert_eq!(next.with_timezone(&Utc), utc(2026, 1, 1, 14, 0));
    assert_eq!(h.next_run_at(&a(), id).await, utc(2026, 1, 1, 14, 0));
    assert_eq!(h.scheduler.tick().await.unwrap().started, 0);

    h.service.delete(&a(), id).await.unwrap();
    assert!(h.service.list(&a()).await.unwrap().is_empty());
    assert!(matches!(
        h.service.delete(&a(), id).await,
        Err(ScheduleError::NotFound)
    ));
}

#[tokio::test]
async fn run_now_runs_once_without_changing_next_run_at() {
    let h = harness().await;
    let id = h.add(&a(), "0 9 * * *").await;
    let next = h.next_run_at(&a(), id).await;

    h.service.run_now(&a(), id).await.unwrap();
    h.scheduler.wait_idle().await;

    assert_eq!(h.next_run_at(&a(), id).await, next);
    assert_eq!(h.sent().len(), 1);
    let runs = h.runs(&a(), id).await;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, RunStatus::Succeeded);
}

#[tokio::test]
async fn run_now_refuses_while_previous_run_is_in_progress() {
    let h = harness().await;
    let id = h.add(&a(), "0 9 * * *").await;
    h.store.start_run(&a(), id).await.unwrap().unwrap();
    assert!(matches!(
        h.service.run_now(&a(), id).await,
        Err(ScheduleError::AlreadyRunning)
    ));
}

// --------------------------------------------------------- 11.2 execution

#[tokio::test]
async fn due_run_posts_new_thread_labelled_with_the_schedule_and_uses_a_new_conversation_each_time()
{
    let h = harness().await;
    let id = h.add(&a(), "0 * * * *").await;

    // Not due yet.
    assert_eq!(h.scheduler.tick().await.unwrap().started, 0);

    h.clock.set(utc(2026, 1, 1, 11, 0));
    assert_eq!(h.scheduler.tick().await.unwrap().started, 1);
    // A second tick at the same moment does not run it again.
    assert_eq!(h.scheduler.tick().await.unwrap().started, 0);
    h.scheduler.wait_idle().await;
    assert_eq!(h.next_run_at(&a(), id).await, utc(2026, 1, 1, 12, 0));

    h.clock.set(utc(2026, 1, 1, 12, 0));
    assert_eq!(h.scheduler.tick().await.unwrap().started, 1);
    h.scheduler.wait_idle().await;

    let sent = h.sent();
    assert_eq!(sent.len(), 2);
    let short_id = &id.to_string()[..8];
    for (target, msg) in &sent {
        match target {
            OutboundTarget::NewConversation {
                channel_kind,
                channel_key,
                title,
            } => {
                assert_eq!(channel_kind, FakeChannel::KIND);
                assert_eq!(channel_key, "chan-1");
                assert!(title.contains(short_id), "{title}");
                assert!(title.contains("summarize yesterday"), "{title}");
            }
            other => panic!("expected a new conversation, got {other:?}"),
        }
        assert!(msg.text.contains(&id.to_string()), "{}", msg.text);
        assert!(
            msg.text.ends_with("\n\nsummarize yesterday"),
            "{}",
            msg.text
        );
    }

    let conversations = h.runner.conversations();
    assert_eq!(conversations.len(), 2);
    assert_ne!(
        conversations[0], conversations[1],
        "each run needs a new conversation"
    );

    let runs = h.runs(&a(), id).await;
    assert_eq!(runs.len(), 2);
    assert!(runs.iter().all(|r| r.status == RunStatus::Succeeded));

    // Replies in the result thread can continue the run's conversation.
    let delivered = h.runner.delivered.lock().unwrap().clone();
    assert_eq!(delivered.len(), 2);
    assert_eq!(delivered[0].0, a());
    assert_eq!(delivered[0].1, Some(conversations[0]));
    assert_eq!(delivered[0].2.conversation_key, "conv-1");
}

#[tokio::test]
async fn only_the_owning_agents_runtime_is_used() {
    let h = harness().await;
    h.add(&a(), "0 * * * *").await;
    h.add(&b(), "30 * * * *").await;
    h.clock.set(utc(2026, 1, 1, 11, 0));
    h.scheduler.tick().await.unwrap();
    h.scheduler.wait_idle().await;
    assert_eq!(h.runner.executed_agents(), [a()]);
}

// ------------------------------------------------ 11.3 failures / overlap

#[tokio::test]
async fn failure_is_reported_in_the_channel_and_schedule_stays_enabled() {
    let h = harness().await;
    let id = h.add(&a(), "0 * * * *").await;
    h.runner
        .push_failure("The run timed out after 5s and was stopped.", "timed out");

    h.clock.set(utc(2026, 1, 1, 11, 0));
    h.scheduler.tick().await.unwrap();
    h.scheduler.wait_idle().await;

    let sent = h.sent();
    assert_eq!(sent.len(), 1);
    assert!(matches!(sent[0].0, OutboundTarget::NewConversation { .. }));
    assert!(sent[0].1.text.contains("timed out"), "{}", sent[0].1.text);

    let runs = h.runs(&a(), id).await;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, RunStatus::Failed);
    assert!(runs[0].detail.contains("timed out"), "{}", runs[0].detail);
    assert!(runs[0].finished_at.is_some());

    let schedule = h.store.schedule(&a(), id).await.unwrap().unwrap();
    assert!(!schedule.paused, "schedule stays enabled");
    assert_eq!(schedule.next_run_at, utc(2026, 1, 1, 12, 0));
    // No delivery-continuation for a failed run is required, but it is harmless.

    // The next fire time works normally.
    h.clock.set(utc(2026, 1, 1, 12, 0));
    assert_eq!(h.scheduler.tick().await.unwrap().started, 1);
    h.scheduler.wait_idle().await;
    assert_eq!(h.runs(&a(), id).await[0].status, RunStatus::Succeeded);
}

#[tokio::test]
async fn failure_detail_is_recorded_but_only_the_user_text_is_delivered() {
    let h = harness().await;
    let id = h.add(&a(), "0 * * * *").await;
    h.runner.push_failure(
        "Sorry, the agent run failed.",
        "internal: boom at /secret/path",
    );
    h.service.run_now(&a(), id).await.unwrap();
    h.scheduler.wait_idle().await;
    let text = &h.sent()[0].1.text;
    assert!(text.contains("Sorry, the agent run failed."), "{text}");
    assert!(!text.contains("boom"), "{text}");
    let runs = h.runs(&a(), id).await;
    assert_eq!(runs[0].status, RunStatus::Failed);
    assert!(runs[0].detail.contains("boom"), "{}", runs[0].detail);
}

#[tokio::test]
async fn due_schedule_with_unfinished_previous_run_is_skipped_and_recorded() {
    let h = harness().await;
    let id = h.add(&a(), "0 * * * *").await;
    let previous = h.store.start_run(&a(), id).await.unwrap().unwrap();

    h.clock.set(utc(2026, 1, 1, 11, 0));
    let report = h.scheduler.tick().await.unwrap();
    assert_eq!((report.started, report.skipped), (0, 1));
    h.scheduler.wait_idle().await;

    assert!(h.runner.executed.lock().unwrap().is_empty());
    assert!(h.sent().is_empty());
    assert_eq!(h.next_run_at(&a(), id).await, utc(2026, 1, 1, 12, 0));
    let runs = h.runs(&a(), id).await;
    let skipped = runs
        .iter()
        .find(|r| r.status == RunStatus::Skipped)
        .unwrap();
    assert!(skipped.detail.contains("in progress"), "{}", skipped.detail);
    assert!(
        runs.iter()
            .any(|r| r.id == previous && r.finished_at.is_none())
    );
}

#[tokio::test]
async fn overlapping_real_runs_are_skipped() {
    let slow = FakeRunner::with_delay(StdDuration::from_millis(300));
    let every_minute = SchedulerSettings {
        min_interval: StdDuration::from_secs(60),
        ..settings()
    };
    let h = harness_with(vec![agent_spec("agent-a")], every_minute, None, slow).await;
    let id = h.add(&a(), "* * * * *").await;

    h.clock.set(utc(2026, 1, 1, 10, 31));
    assert_eq!(h.scheduler.tick().await.unwrap().started, 1);
    h.clock.set(utc(2026, 1, 1, 10, 32));
    assert_eq!(h.scheduler.tick().await.unwrap().skipped, 1);
    h.scheduler.wait_idle().await;

    let statuses: Vec<_> = h.runs(&a(), id).await.iter().map(|r| r.status).collect();
    assert_eq!(statuses.len(), 2);
    assert!(statuses.contains(&RunStatus::Succeeded));
    assert!(statuses.contains(&RunStatus::Skipped));
    assert_eq!(h.runner.executed.lock().unwrap().len(), 1);
}

// ------------------------------------------------------ 11.4 restart

/// Creates an hourly schedule, "stops" the platform at 11:30 and restarts it
/// five hours later (16:30) with the given catch-up window.
async fn restart_after_five_hours(catch_up: StdDuration) -> (Harness, ScheduleId) {
    let store = Store::open_in_memory().await.unwrap();
    let before = harness_with(
        vec![agent_spec("agent-a")],
        settings(),
        Some(store.clone()),
        FakeRunner::default(),
    )
    .await;
    let id = before.add(&a(), "0 * * * *").await;
    before.clock.set(utc(2026, 1, 1, 11, 0));
    before.scheduler.tick().await.unwrap();
    before.scheduler.wait_idle().await;
    assert_eq!(before.next_run_at(&a(), id).await, utc(2026, 1, 1, 12, 0));
    // A run is in progress when the platform goes down at 11:30.
    let interrupted = store.start_run(&a(), id).await.unwrap().unwrap();
    drop(before);

    let after = harness_with(
        vec![agent_spec("agent-a")],
        SchedulerSettings {
            catch_up_window: catch_up,
            ..settings()
        },
        Some(store),
        FakeRunner::default(),
    )
    .await;
    after.clock.set(utc(2026, 1, 1, 16, 30));
    let report = after.scheduler.startup().await.unwrap();
    assert_eq!(report.interrupted_runs_closed, 1);
    let runs = after.runs(&a(), id).await;
    let closed = runs.iter().find(|r| r.id == interrupted).unwrap();
    assert_eq!(closed.status, RunStatus::Failed);
    (after, id)
}

#[tokio::test]
async fn restart_after_five_hours_catches_up_at_most_once_within_window() {
    // Spec scenario: hourly schedule, 5h downtime, 2h catch-up window. The
    // most recent missed fire time (16:00) is 30 minutes ago → run once.
    let (h, id) = restart_after_five_hours(StdDuration::from_secs(2 * 3600)).await;
    h.scheduler.wait_idle().await;

    assert_eq!(
        h.runner.executed.lock().unwrap().len(),
        1,
        "exactly one catch-up run"
    );
    assert_eq!(h.sent().len(), 1);
    assert!(
        h.sent()[0].1.text.contains("catch-up"),
        "{}",
        h.sent()[0].1.text
    );
    assert_eq!(h.next_run_at(&a(), id).await, utc(2026, 1, 1, 17, 0));

    // Ticking right after startup does not run the missed times again.
    assert_eq!(h.scheduler.tick().await.unwrap().started, 0);
    // Then the normal cadence continues.
    h.clock.set(utc(2026, 1, 1, 17, 0));
    assert_eq!(h.scheduler.tick().await.unwrap().started, 1);
    h.scheduler.wait_idle().await;
    assert_eq!(h.runner.executed.lock().unwrap().len(), 2);
    assert_eq!(h.next_run_at(&a(), id).await, utc(2026, 1, 1, 18, 0));
}

#[tokio::test]
async fn restart_skips_missed_run_older_than_the_window() {
    // Same downtime, but the most recent missed time (16:00) is 30 minutes
    // ago and the window is only 20 minutes → nothing runs.
    let (h, id) = restart_after_five_hours(StdDuration::from_secs(20 * 60)).await;
    h.scheduler.wait_idle().await;
    assert!(h.runner.executed.lock().unwrap().is_empty());
    assert!(h.sent().is_empty());
    assert_eq!(h.next_run_at(&a(), id).await, utc(2026, 1, 1, 17, 0));
    assert_eq!(h.scheduler.tick().await.unwrap().started, 0);
}

#[tokio::test]
async fn restart_leaves_paused_and_future_schedules_alone() {
    let h = harness().await;
    let paused = h.add(&a(), "0 * * * *").await;
    h.service.pause(&a(), paused).await.unwrap();
    let daily = h.add(&a(), "0 9 * * *").await;
    h.clock.set(utc(2026, 1, 1, 12, 10));
    let report = h.scheduler.startup().await.unwrap();
    assert_eq!(report.caught_up, 0);
    assert_eq!(h.next_run_at(&a(), paused).await, utc(2026, 1, 1, 11, 0));
    assert_eq!(h.next_run_at(&a(), daily).await, utc(2026, 1, 2, 9, 0));
}

// ------------------------------------------------- disabled agents

#[tokio::test]
async fn disabled_agents_schedule_is_not_executed_and_data_is_kept() {
    let mut disabled = agent_spec("agent-a");
    disabled.disabled = true;
    let store = Store::open_in_memory().await.unwrap();
    let enabled = harness_with(
        vec![agent_spec("agent-a")],
        settings(),
        Some(store.clone()),
        FakeRunner::default(),
    )
    .await;
    let id = enabled.add(&a(), "0 * * * *").await;
    drop(enabled);

    let h = harness_with(
        vec![disabled],
        settings(),
        Some(store),
        FakeRunner::default(),
    )
    .await;
    h.clock.set(utc(2026, 1, 1, 11, 0));
    assert_eq!(h.scheduler.startup().await.unwrap().caught_up, 0);
    assert_eq!(h.scheduler.tick().await.unwrap(), Default::default());
    h.scheduler.wait_idle().await;

    assert!(h.runner.executed.lock().unwrap().is_empty());
    assert!(h.sent().is_empty());
    assert!(h.runs(&a(), id).await.is_empty());
    let schedule = h.store.schedule(&a(), id).await.unwrap().unwrap();
    assert!(!schedule.paused);
    // Documented decision: next_run_at does not advance while disabled.
    assert_eq!(schedule.next_run_at, utc(2026, 1, 1, 11, 0));
    assert!(matches!(
        h.service.run_now(&a(), id).await,
        Err(ScheduleError::AgentDisabled(_))
    ));
}

#[tokio::test]
async fn unknown_agent_is_rejected() {
    let h = harness().await;
    let ghost = AgentId::new("ghost").unwrap();
    assert!(matches!(
        h.service.list(&ghost).await,
        Err(ScheduleError::UnknownAgent(_))
    ));
}

#[tokio::test]
async fn run_loop_stops_on_shutdown() {
    let h = harness().await;
    let id = h.add(&a(), "0 * * * *").await;
    h.clock.set(utc(2026, 1, 1, 11, 0));
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let scheduler = h.scheduler.clone();
    let task = tokio::spawn(async move {
        scheduler
            .run(async {
                rx.await.ok();
            })
            .await;
    });
    // The first tick fires immediately.
    for _ in 0..100 {
        if !h.runs(&a(), id).await.is_empty() {
            break;
        }
        tokio::time::sleep(StdDuration::from_millis(10)).await;
    }
    tx.send(()).unwrap();
    task.await.unwrap();
    h.scheduler.wait_idle().await;
    assert_eq!(h.runs(&a(), id).await.len(), 1);
}
