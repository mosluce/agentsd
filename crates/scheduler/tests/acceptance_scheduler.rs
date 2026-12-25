//! Acceptance tests for the scheduled-tasks spec (tasks 11.1–11.5) and the
//! agent-management "disabled agent's schedule comes due" scenario.
//!
//! Each test names the spec scenario or task verification clause it covers.
//! Everything runs against an in-memory store, fake adapters and a manual clock.

mod common;

#[allow(unused_imports)]
use agents_store::testing::TestTenantExt as _;
use std::sync::{Arc, Mutex};
use std::time::Duration as StdDuration;

use agents_core::channel::{
    ChannelAdapter, ChannelError, ConversationRef, InboundHandler, OutboundMessage, OutboundTarget,
};
use agents_core::config::LimitsConfig;
use agents_core::testing::{FakeChannel, agent_spec};
use agents_core::{AgentId, AgentSpec};
use agents_scheduler::{
    DEFAULT_TICK_INTERVAL, ManualClock, NewScheduleRequest, ScheduleError, ScheduleService,
    ScheduleStatus, Scheduler, SchedulerDeps, SchedulerSettings,
};
use agents_store::{RunStatus, ScheduleId, Store};
use chrono::{DateTime, TimeZone, Utc};
use common::FakeRunner;

fn agent(id: &str) -> AgentId {
    AgentId::new(id).unwrap()
}

fn a() -> AgentId {
    agent("agent-a")
}

fn b() -> AgentId {
    agent("agent-b")
}

fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap()
}

fn settings() -> SchedulerSettings {
    SchedulerSettings {
        tick_interval: StdDuration::from_secs(15),
        min_interval: StdDuration::from_secs(300),
        catch_up_window: StdDuration::from_secs(2 * 3600),
        run_timeout: StdDuration::from_secs(5),
    }
}

/// A channel adapter whose `send` always fails.
#[derive(Default)]
struct BrokenChannel {
    attempts: Mutex<usize>,
}

#[async_trait::async_trait]
impl ChannelAdapter for BrokenChannel {
    fn kind(&self) -> &'static str {
        "broken"
    }
    async fn run(&self, _handler: Arc<dyn InboundHandler>) -> Result<(), ChannelError> {
        Ok(())
    }
    async fn send(
        &self,
        _target: OutboundTarget,
        _msg: OutboundMessage,
    ) -> Result<ConversationRef, ChannelError> {
        *self.attempts.lock().unwrap() += 1;
        Err(ChannelError::Other("discord is down".into()))
    }
    async fn indicate_working(&self, _c: &ConversationRef) -> Result<(), ChannelError> {
        Ok(())
    }
}

struct H {
    store: Store,
    runner: Arc<FakeRunner>,
    channel: Arc<FakeChannel>,
    broken: Arc<BrokenChannel>,
    clock: Arc<ManualClock>,
    scheduler: Scheduler,
    svc: ScheduleService,
}

struct Opts {
    agents: Vec<AgentSpec>,
    settings: SchedulerSettings,
    store: Option<Store>,
    runner: FakeRunner,
    now: DateTime<Utc>,
}

impl Default for Opts {
    fn default() -> Self {
        Self {
            agents: vec![agent_spec("agent-a"), agent_spec("agent-b")],
            settings: settings(),
            store: None,
            runner: FakeRunner::default(),
            // Thursday.
            now: utc(2026, 1, 1, 10, 30),
        }
    }
}

async fn build(o: Opts) -> H {
    let store = match o.store {
        Some(s) => s,
        None => Store::open_in_memory().await.unwrap(),
    };
    agents_store::testing::register_test_agents(&store, &o.agents)
        .await
        .unwrap();
    // Results may only go to channels bound to the agent: `agent-x` is bound
    // to `chan-x` (on both test adapters).
    for agent in &o.agents {
        let channel = format!("chan-{}", agent.id.as_str().trim_start_matches("agent-"));
        for kind in [FakeChannel::KIND, "broken"] {
            store
                .tenant(agent.tenant_id)
                .bind_channel(kind, &channel, agent.key, "admin")
                .await
                .unwrap();
        }
    }
    let runner = Arc::new(o.runner);
    let channel = Arc::new(FakeChannel::default());
    let broken = Arc::new(BrokenChannel::default());
    let clock = Arc::new(ManualClock::new(o.now));
    let scheduler = Scheduler::new(SchedulerDeps {
        store: store.clone(),
        runner: runner.clone(),
        channels: Arc::new(agents_core::channel::SharedChannels::new(vec![
            channel.clone(),
            broken.clone(),
        ])),
        agents: Arc::new(agents_scheduler::StaticAgents::new(o.agents.clone())),
        clock: clock.clone(),
        gate: Arc::new(agents_scheduler::AllowAll),
        settings: o.settings,
    });
    let svc = scheduler.service(agents_core::testing::TEST_TENANT_ID);
    H {
        store,
        runner,
        channel,
        broken,
        clock,
        scheduler,
        svc,
    }
}

async fn h() -> H {
    build(Opts::default()).await
}

fn req(cron: &str, tz: &str, prompt: &str) -> NewScheduleRequest {
    NewScheduleRequest {
        channel_kind: FakeChannel::KIND.into(),
        channel_key: "chan-a".into(),
        cron: cron.into(),
        timezone: tz.into(),
        prompt: prompt.into(),
        created_by: "admin".into(),
    }
}

impl H {
    async fn add(&self, agent: &AgentId, cron: &str, tz: &str) -> ScheduleId {
        let channel = format!("chan-{}", agent.as_str().trim_start_matches("agent-"));
        self.svc
            .add(
                agent,
                NewScheduleRequest {
                    channel_key: channel,
                    ..req(cron, tz, "daily digest")
                },
            )
            .await
            .unwrap()
            .id
    }

    async fn next(&self, agent: &AgentId, id: ScheduleId) -> DateTime<Utc> {
        self.store
            .schedule(agent, id)
            .await
            .unwrap()
            .unwrap()
            .next_run_at
    }

    fn executed_agents(&self) -> Vec<AgentId> {
        self.runner.executed_agents()
    }

    fn sent(&self) -> Vec<(OutboundTarget, OutboundMessage)> {
        self.channel.sent.lock().unwrap().clone()
    }

    async fn runs(&self, agent: &AgentId, id: ScheduleId) -> Vec<agents_store::ScheduleRun> {
        self.store.list_runs(agent, id, 100).await.unwrap()
    }
}

// ============================================================ 建立排程 (11.1)

/// Scenario 建立合法排程: the stored schedule belongs to Agent A, delivers to
/// the given (current) channel, and the reply carries id + next run time in
/// the schedule's own time zone.
#[tokio::test]
async fn create_valid_schedule_belongs_to_agent_and_reports_next_run_in_tz() {
    let h = h().await;
    let created = h
        .svc
        .add(&a(), req("0 9 * * 1-5", "Asia/Taipei", "整理昨天的待辦"))
        .await
        .unwrap();
    assert_eq!(created.next_run_at.timezone(), chrono_tz::Asia::Taipei);
    assert_eq!(
        created.next_run_at.to_rfc3339(),
        "2026-01-02T09:00:00+08:00"
    );

    let mine = h.store.list_schedules(&a()).await.unwrap();
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0].id, created.id);
    assert_eq!(mine[0].agent_key, agents_store::testing::key_of(&a()));
    assert_eq!(mine[0].channel_kind, FakeChannel::KIND);
    assert_eq!(mine[0].channel_key, "chan-a");
    assert_eq!(mine[0].prompt, "整理昨天的待辦");
    assert_eq!(mine[0].created_by, "admin");
    assert!(h.store.list_schedules(&b()).await.unwrap().is_empty());
}

/// Next run time skips weekends (Friday after 09:00 Taipei → Monday).
#[tokio::test]
async fn create_on_friday_evening_next_run_is_monday() {
    let h = build(Opts {
        now: utc(2026, 1, 2, 12, 0), // Friday 20:00 Taipei
        ..Opts::default()
    })
    .await;
    let created = h
        .svc
        .add(&a(), req("0 9 * * 1-5", "Asia/Taipei", "p"))
        .await
        .unwrap();
    assert_eq!(
        created.next_run_at.to_rfc3339(),
        "2026-01-05T09:00:00+08:00"
    );
}

/// The next run time follows the wall clock of the time zone across DST.
#[tokio::test]
async fn create_next_run_respects_daylight_saving_time() {
    // Saturday 2026-03-07 15:00 UTC = 10:00 EST. DST starts Sunday 03-08.
    let h = build(Opts {
        now: utc(2026, 3, 7, 15, 0),
        ..Opts::default()
    })
    .await;
    let created = h
        .svc
        .add(&a(), req("0 9 * * *", "America/New_York", "p"))
        .await
        .unwrap();
    assert_eq!(
        created.next_run_at.to_rfc3339(),
        "2026-03-08T09:00:00-04:00"
    );
    assert_eq!(h.next(&a(), created.id).await, utc(2026, 3, 8, 13, 0));
}

/// Scenario 不合法的 cron 表示式: rejected with a reason, nothing stored.
#[tokio::test]
async fn invalid_cron_or_unknown_tz_is_rejected_with_reason_and_nothing_stored() {
    let h = h().await;
    for cron in [
        "",
        "* * *",
        "60 * * * *",
        "0 9 * * 8",
        "0 9 32 * *",
        "@@daily",
    ] {
        let err = h
            .svc
            .add(&a(), req(cron, "UTC", "p"))
            .await
            .expect_err(cron);
        assert!(
            matches!(err, ScheduleError::InvalidCron { .. }),
            "{cron:?}: {err:?}"
        );
        assert!(!err.to_string().is_empty());
    }
    for tz in ["", "Taipei", "Asia/Taipeii", "GMT+25"] {
        let err = h
            .svc
            .add(&a(), req("0 9 * * *", tz, "p"))
            .await
            .expect_err(tz);
        assert!(
            matches!(err, ScheduleError::UnknownTimeZone(_)),
            "{tz:?}: {err:?}"
        );
        assert!(err.to_string().contains("time zone"), "{err}");
    }
    assert!(h.store.list_schedules(&a()).await.unwrap().is_empty());
}

/// Scenario 間隔過短: the minimum interval comes from the hosting
/// configuration and the error states it.
#[tokio::test]
async fn too_short_interval_uses_configured_minimum_and_states_it() {
    let limits = LimitsConfig {
        schedule_min_interval_secs: 3600,
        ..LimitsConfig::default()
    };
    let h = build(Opts {
        settings: SchedulerSettings::from_limits(&limits),
        ..Opts::default()
    })
    .await;
    // Every 30 minutes < 1h.
    let err = h
        .svc
        .add(&a(), req("*/30 * * * *", "UTC", "p"))
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            ScheduleError::IntervalTooShort {
                min_secs: 3600,
                actual_secs: 1800
            }
        ),
        "{err:?}"
    );
    assert!(err.to_string().contains("1h"), "{err}");
    // Irregular list: 09:00 and 09:10 → next two fire times are 10 minutes apart.
    assert!(matches!(
        h.svc.add(&a(), req("0,10 9 * * *", "UTC", "p")).await,
        Err(ScheduleError::IntervalTooShort { .. })
    ));
    // Hourly is exactly the minimum → accepted.
    h.svc.add(&a(), req("0 * * * *", "UTC", "p")).await.unwrap();
    assert_eq!(h.store.list_schedules(&a()).await.unwrap().len(), 1);
}

#[test]
fn settings_come_from_config_limits_and_tick_every_15s() {
    let limits = LimitsConfig {
        schedule_min_interval_secs: 120,
        schedule_catch_up_secs: 7200,
        run_timeout_secs: 42,
        ..LimitsConfig::default()
    };
    let s = SchedulerSettings::from_limits(&limits);
    assert_eq!(s.min_interval, StdDuration::from_secs(120));
    assert_eq!(s.catch_up_window, StdDuration::from_secs(7200));
    assert_eq!(s.run_timeout, StdDuration::from_secs(42));
    assert_eq!(s.tick_interval, StdDuration::from_secs(15));
    assert_eq!(DEFAULT_TICK_INTERVAL, StdDuration::from_secs(15));
}

// ================================================ 排程執行與結果遞送 (11.2)

/// Scenario 排程到期: the due run happens at the correct UTC instant of a
/// non-UTC schedule and the result lands in a new thread of that channel.
#[tokio::test]
async fn due_schedule_in_taipei_fires_at_correct_instant_into_new_thread() {
    let h = h().await;
    let id = h.add(&a(), "0 9 * * *", "Asia/Taipei").await;
    assert_eq!(h.next(&a(), id).await, utc(2026, 1, 2, 1, 0));

    h.clock.set(utc(2026, 1, 2, 0, 59));
    assert_eq!(h.scheduler.tick().await.unwrap().started, 0);
    h.clock.set(utc(2026, 1, 2, 1, 0));
    assert_eq!(h.scheduler.tick().await.unwrap().started, 1);
    h.scheduler.wait_idle().await;

    assert_eq!(h.next(&a(), id).await, utc(2026, 1, 3, 1, 0));
    let sent = h.sent();
    assert_eq!(sent.len(), 1);
    let OutboundTarget::NewConversation {
        channel_kind,
        channel_key,
        title,
    } = &sent[0].0
    else {
        panic!("result must open a new thread, got {:?}", sent[0].0);
    };
    assert_eq!(channel_kind, FakeChannel::KIND);
    assert_eq!(channel_key, "chan-a");
    assert!(
        title.contains(&id.to_string()[..8]),
        "title identifies the schedule: {title}"
    );
    assert!(
        sent[0].1.text.contains("daily digest"),
        "{}",
        sent[0].1.text
    );
}

/// A late tick (e.g. after a long GC pause) still runs once and next_run_at
/// moves to the first fire time after now, not to the missed slot.
#[tokio::test]
async fn late_tick_runs_once_and_advances_past_now() {
    let h = h().await;
    let id = h.add(&a(), "0 * * * *", "UTC").await;
    h.clock.set(utc(2026, 1, 1, 13, 20)); // 11:00, 12:00 and 13:00 have passed
    assert_eq!(h.scheduler.tick().await.unwrap().started, 1);
    h.scheduler.wait_idle().await;
    assert_eq!(h.next(&a(), id).await, utc(2026, 1, 1, 14, 0));
    assert_eq!(h.scheduler.tick().await.unwrap().started, 0);
    assert_eq!(h.executed_agents().len(), 1);
}

/// "每次排程執行 MUST 使用新的對話": manual and scheduled runs of the same
/// schedule never reuse a conversation, not even the one continued in the
/// result thread of an earlier run.
#[tokio::test]
async fn every_run_of_a_schedule_uses_a_fresh_conversation() {
    let h = h().await;
    let id = h.add(&a(), "0 * * * *", "UTC").await;
    h.svc.run_now(&a(), id).await.unwrap();
    h.scheduler.wait_idle().await;
    for hour in 11..=13 {
        h.clock.set(utc(2026, 1, 1, hour, 0));
        h.scheduler.tick().await.unwrap();
        h.scheduler.wait_idle().await;
    }
    let conversations: Vec<String> = h
        .runner
        .conversations()
        .iter()
        .map(|c| c.to_string())
        .collect();
    assert_eq!(conversations.len(), 4);
    let mut unique = conversations.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), 4, "conversations reused: {conversations:?}");
    // Every run opened its own thread.
    let keys: Vec<_> = h
        .sent()
        .iter()
        .map(|(t, _)| matches!(t, OutboundTarget::NewConversation { .. }))
        .collect();
    assert_eq!(keys, [true; 4]);
}

/// Due schedules of several agents in the same tick each run with their own
/// agent and deliver to their own channel.
#[tokio::test]
async fn due_schedules_of_multiple_agents_run_with_their_own_agent() {
    let h = h().await;
    let sa = h.add(&a(), "0 * * * *", "UTC").await;
    let sb = h
        .svc
        .add(
            &b(),
            NewScheduleRequest {
                channel_key: "chan-b".into(),
                ..req("0 * * * *", "UTC", "b prompt")
            },
        )
        .await
        .unwrap()
        .id;
    h.clock.set(utc(2026, 1, 1, 11, 0));
    assert_eq!(h.scheduler.tick().await.unwrap().started, 2);
    h.scheduler.wait_idle().await;

    let mut executed = h.executed_agents();
    executed.sort_by_key(|a| a.to_string());
    assert_eq!(executed, [a(), b()]);
    let mut keys: Vec<_> = h
        .sent()
        .into_iter()
        .map(|(t, m)| match t {
            OutboundTarget::NewConversation { channel_key, .. } => (channel_key, m.text),
            other => panic!("{other:?}"),
        })
        .collect();
    keys.sort();
    assert_eq!(keys[0].0, "chan-a");
    assert!(keys[0].1.contains(&sa.to_string()));
    assert_eq!(keys[1].0, "chan-b");
    assert!(keys[1].1.contains(&sb.to_string()));
    assert!(keys[1].1.contains("b prompt"));
    assert_eq!(h.runs(&a(), sa).await.len(), 1);
    assert_eq!(h.runs(&b(), sb).await.len(), 1);
}

// ==================================================== 排程執行失敗 (11.3)

/// Scenario 排程執行失敗 (sandbox error): reason is posted to the schedule's
/// channel, run recorded as failed, schedule stays enabled and keeps its
/// normal cadence.
#[tokio::test]
async fn sandbox_failure_is_reported_to_the_schedule_channel_and_schedule_stays_enabled() {
    let h = h().await;
    let id = h.add(&a(), "0 * * * *", "UTC").await;
    h.runner.push_failure(
        "The execution environment is unavailable right now.",
        "sandbox unavailable: docker not running",
    );
    h.clock.set(utc(2026, 1, 1, 11, 0));
    h.scheduler.tick().await.unwrap();
    h.scheduler.wait_idle().await;

    let sent = h.sent();
    assert_eq!(sent.len(), 1);
    match &sent[0].0 {
        OutboundTarget::NewConversation { channel_key, .. } => assert_eq!(channel_key, "chan-a"),
        other => panic!("{other:?}"),
    }
    assert!(
        sent[0].1.text.contains(&id.to_string()),
        "failure message identifies the schedule: {}",
        sent[0].1.text
    );
    let runs = h.runs(&a(), id).await;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, RunStatus::Failed);
    assert!(!runs[0].detail.is_empty());
    assert!(runs[0].finished_at.is_some());

    let info = &h.svc.list(&a()).await.unwrap()[0];
    assert_eq!(info.status, ScheduleStatus::Active);
    assert_eq!(info.next_run_at.with_timezone(&Utc), utc(2026, 1, 1, 12, 0));
}

/// If even delivering the result fails, the run is finished as failed (never
/// left `running`, which would block the schedule forever) and the schedule
/// stays enabled.
#[tokio::test]
async fn delivery_failure_finishes_run_as_failed_and_does_not_block_schedule() {
    let h = h().await;
    let id = h
        .svc
        .add(
            &a(),
            NewScheduleRequest {
                channel_kind: "broken".into(),
                ..req("0 * * * *", "UTC", "p")
            },
        )
        .await
        .unwrap()
        .id;
    h.clock.set(utc(2026, 1, 1, 11, 0));
    h.scheduler.tick().await.unwrap();
    h.scheduler.wait_idle().await;
    assert_eq!(*h.broken.attempts.lock().unwrap(), 1);
    let runs = h.runs(&a(), id).await;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, RunStatus::Failed);
    assert!(
        runs[0].detail.contains("discord is down"),
        "{}",
        runs[0].detail
    );
    assert!(!h.store.has_unfinished_run(&a(), id).await.unwrap());

    h.clock.set(utc(2026, 1, 1, 12, 0));
    let report = h.scheduler.tick().await.unwrap();
    assert_eq!((report.started, report.skipped), (1, 0));
    h.scheduler.wait_idle().await;
}

#[tokio::test]
async fn add_rejects_channel_without_adapter() {
    let h = h().await;
    let err = h
        .svc
        .add(
            &a(),
            NewScheduleRequest {
                channel_kind: "slack".into(),
                ..req("0 9 * * *", "UTC", "p")
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, ScheduleError::UnsupportedChannel(_)),
        "{err:?}"
    );
}

// ================================================ 同一排程不重疊 (11.3)

/// Scenario 前一次仍在執行, where the previous run is a manual `/schedule run`
/// still in progress when the schedule comes due.
#[tokio::test]
async fn due_run_is_skipped_while_manual_run_is_in_progress() {
    let h = build(Opts {
        runner: FakeRunner::with_delay(StdDuration::from_millis(300)),
        ..Opts::default()
    })
    .await;
    let id = h.add(&a(), "0 * * * *", "UTC").await;
    h.svc.run_now(&a(), id).await.unwrap();

    h.clock.set(utc(2026, 1, 1, 11, 0));
    let report = h.scheduler.tick().await.unwrap();
    assert_eq!((report.started, report.skipped), (0, 1));
    h.scheduler.wait_idle().await;

    let runs = h.runs(&a(), id).await;
    let statuses: Vec<_> = runs.iter().map(|r| r.status).collect();
    assert_eq!(statuses.len(), 2, "{statuses:?}");
    assert!(statuses.contains(&RunStatus::Succeeded));
    let skipped = runs
        .iter()
        .find(|r| r.status == RunStatus::Skipped)
        .unwrap();
    assert!(!skipped.detail.is_empty(), "skip reason recorded");
    assert_eq!(h.executed_agents().len(), 1);
    assert_eq!(h.next(&a(), id).await, utc(2026, 1, 1, 12, 0));
}

/// Overlap is per schedule: another schedule of the same agent still runs.
#[tokio::test]
async fn overlap_of_one_schedule_does_not_block_other_schedules() {
    let h = h().await;
    let busy = h.add(&a(), "0 * * * *", "UTC").await;
    let other = h.add(&a(), "0 */2 * * *", "UTC").await;
    h.store.start_run(&a(), busy).await.unwrap().unwrap();
    h.clock.set(utc(2026, 1, 1, 12, 0));
    let report = h.scheduler.tick().await.unwrap();
    assert_eq!((report.started, report.skipped), (1, 1));
    h.scheduler.wait_idle().await;
    assert_eq!(h.runs(&a(), other).await[0].status, RunStatus::Succeeded);
}

// ============================================ 重啟後的排程行為 (11.4)

/// Builds a restarted platform on `store` at `now`.
async fn restart(store: Store, now: DateTime<Utc>, window_secs: u64) -> H {
    build(Opts {
        agents: vec![agent_spec("agent-a"), agent_spec("agent-b")],
        settings: SchedulerSettings {
            catch_up_window: StdDuration::from_secs(window_secs),
            ..settings()
        },
        store: Some(store),
        now,
        ..Opts::default()
    })
    .await
}

/// Spec scenario 停機期間錯過多次 exactly as written: hourly schedule, 5 hours
/// of downtime (from 11:05 to 16:05), catch-up window 2h. The most recent
/// missed fire time (16:00) is within 2h → exactly one run, then the normal
/// cadence (17:00) continues; schedules survive the restart.
#[tokio::test]
async fn spec_hourly_schedule_five_hour_downtime_two_hour_window() {
    let store = Store::open_in_memory().await.unwrap();
    let before = build(Opts {
        store: Some(store.clone()),
        now: utc(2026, 1, 1, 10, 30),
        ..Opts::default()
    })
    .await;
    let id = before.add(&a(), "0 * * * *", "UTC").await;
    before.clock.set(utc(2026, 1, 1, 11, 0));
    before.scheduler.tick().await.unwrap();
    before.scheduler.wait_idle().await;
    drop(before);

    let h = restart(store, utc(2026, 1, 1, 16, 5), 2 * 3600).await;
    // Schedules are kept across restarts.
    assert_eq!(h.svc.list(&a()).await.unwrap().len(), 1);
    let report = h.scheduler.startup().await.unwrap();
    assert_eq!(report.caught_up, 1);
    h.scheduler.wait_idle().await;
    assert_eq!(h.executed_agents().len(), 1, "at most one catch-up run");
    assert_eq!(h.next(&a(), id).await, utc(2026, 1, 1, 17, 0));

    // A subsequent tick (or a second startup) must not catch up again.
    assert_eq!(h.scheduler.tick().await.unwrap().started, 0);
    h.clock.set(utc(2026, 1, 1, 16, 59));
    assert_eq!(h.scheduler.tick().await.unwrap().started, 0);
    h.clock.set(utc(2026, 1, 1, 17, 0));
    assert_eq!(h.scheduler.tick().await.unwrap().started, 1);
    h.scheduler.wait_idle().await;
    let runs = h.runs(&a(), id).await;
    assert_eq!(runs.len(), 3, "11:00 + one catch-up + 17:00");
    assert!(runs.iter().all(|r| r.status == RunStatus::Succeeded));
}

/// Window boundary: "未超過補執行期限" — a missed fire time exactly at the
/// window edge is caught up; one minute beyond it is not.
#[tokio::test]
async fn catch_up_window_boundary_is_inclusive() {
    // Daily 09:00 UTC schedule created the day before.
    for (restart_at, expect) in [
        (utc(2026, 1, 2, 11, 0), 1usize), // missed 09:00, exactly 2h ago
        (utc(2026, 1, 2, 11, 1), 0usize), // 2h01m ago
    ] {
        let store = Store::open_in_memory().await.unwrap();
        let before = build(Opts {
            store: Some(store.clone()),
            now: utc(2026, 1, 1, 10, 0),
            ..Opts::default()
        })
        .await;
        let id = before.add(&a(), "0 9 * * *", "UTC").await;
        assert_eq!(before.next(&a(), id).await, utc(2026, 1, 2, 9, 0));
        drop(before);

        let h = restart(store, restart_at, 2 * 3600).await;
        let report = h.scheduler.startup().await.unwrap();
        h.scheduler.wait_idle().await;
        assert_eq!(report.caught_up, expect, "restart at {restart_at}");
        assert_eq!(h.executed_agents().len(), expect, "restart at {restart_at}");
        assert_eq!(h.next(&a(), id).await, utc(2026, 1, 3, 9, 0));
    }
}

/// The catch-up decision uses the MOST RECENT missed fire time, not the
/// stale next_run_at: a daily schedule down for 3 days whose last missed
/// slot was 30 minutes ago is caught up once.
#[tokio::test]
async fn catch_up_uses_most_recent_missed_time_after_multi_day_downtime() {
    let store = Store::open_in_memory().await.unwrap();
    let before = build(Opts {
        store: Some(store.clone()),
        now: utc(2026, 1, 1, 10, 0),
        ..Opts::default()
    })
    .await;
    let id = before.add(&a(), "0 9 * * *", "UTC").await;
    drop(before);

    let h = restart(store, utc(2026, 1, 4, 9, 30), 2 * 3600).await;
    assert_eq!(h.scheduler.startup().await.unwrap().caught_up, 1);
    h.scheduler.wait_idle().await;
    assert_eq!(h.executed_agents().len(), 1);
    assert_eq!(h.next(&a(), id).await, utc(2026, 1, 5, 9, 0));
    assert_eq!(h.sent().len(), 1);
}

/// Restart catch-up is per agent and isolated: each agent's schedules are
/// handled with its own runtime, and unfinished runs of every agent are closed.
#[tokio::test]
async fn startup_closes_unfinished_runs_of_every_agent() {
    let store = Store::open_in_memory().await.unwrap();
    let before = build(Opts {
        store: Some(store.clone()),
        ..Opts::default()
    })
    .await;
    let sa = before.add(&a(), "0 9 * * *", "UTC").await;
    let sb = before.add(&b(), "0 9 * * *", "UTC").await;
    store.start_run(&a(), sa).await.unwrap().unwrap();
    store.start_run(&b(), sb).await.unwrap().unwrap();
    drop(before);

    let h = restart(store, utc(2026, 1, 1, 10, 40), 2 * 3600).await;
    let report = h.scheduler.startup().await.unwrap();
    assert_eq!(report.interrupted_runs_closed, 2);
    assert!(!h.store.has_unfinished_run(&a(), sa).await.unwrap());
    assert!(!h.store.has_unfinished_run(&b(), sb).await.unwrap());
    // Closed runs no longer block run_now.
    h.svc.run_now(&b(), sb).await.unwrap();
    h.scheduler.wait_idle().await;
    assert_eq!(h.executed_agents(), [b()]);
}

// ========================================================= 管理排程 (11.5)

/// Scenario 列出排程: list shows id, cron, tz, status and next run in the
/// schedule's time zone, and only Agent A's schedules.
#[tokio::test]
async fn list_shows_required_fields_in_schedule_tz_and_only_own_schedules() {
    let h = h().await;
    let s1 = h.add(&a(), "0 9 * * 1-5", "Asia/Taipei").await;
    let s2 = h.add(&a(), "30 8 * * *", "UTC").await;
    h.svc.pause(&a(), s2).await.unwrap();
    for _ in 0..3 {
        h.add(&b(), "0 10 * * *", "UTC").await;
    }

    let list = h.svc.list(&a()).await.unwrap();
    assert_eq!(list.len(), 2);
    let i1 = list.iter().find(|s| s.id == s1).unwrap();
    assert_eq!(i1.cron, "0 9 * * 1-5");
    assert_eq!(i1.timezone, "Asia/Taipei");
    assert_eq!(i1.status, ScheduleStatus::Active);
    assert_eq!(i1.next_run_at.to_rfc3339(), "2026-01-02T09:00:00+08:00");
    let i2 = list.iter().find(|s| s.id == s2).unwrap();
    assert_eq!(i2.status, ScheduleStatus::Paused);
    assert_eq!(h.svc.list(&b()).await.unwrap().len(), 3);
}

/// Scenario 暫停排程: a paused schedule does not fire through any number of
/// due times, nor on restart catch-up, until resumed.
#[tokio::test]
async fn paused_schedule_never_fires_until_resumed() {
    let h = h().await;
    let id = h.add(&a(), "0 * * * *", "UTC").await;
    h.svc.pause(&a(), id).await.unwrap();
    for hour in 11..=15 {
        h.clock.set(utc(2026, 1, 1, hour, 0));
        assert_eq!(h.scheduler.tick().await.unwrap().started, 0);
    }
    assert_eq!(h.scheduler.startup().await.unwrap().caught_up, 0);
    h.scheduler.wait_idle().await;
    assert!(h.executed_agents().is_empty());
    assert!(h.runs(&a(), id).await.is_empty());

    let next = h.svc.resume(&a(), id).await.unwrap();
    assert_eq!(next.with_timezone(&Utc), utc(2026, 1, 1, 16, 0));
    h.clock.set(utc(2026, 1, 1, 16, 0));
    assert_eq!(h.scheduler.tick().await.unwrap().started, 1);
    h.scheduler.wait_idle().await;
}

/// Scenario 操作其他 Agent 的排程: every management operation from Agent A on
/// Agent B's schedule id is "not found" (same error as a random id), and B's
/// schedule, runs and execution are unaffected — B's schedule still fires.
#[tokio::test]
async fn cross_agent_operations_look_like_unknown_ids_and_leave_target_working() {
    let h = h().await;
    let sb = h.add(&b(), "0 * * * *", "UTC").await;
    let random = ScheduleId(uuid::Uuid::new_v4());
    for id in [sb, random] {
        assert!(matches!(
            h.svc.pause(&a(), id).await,
            Err(ScheduleError::NotFound)
        ));
        assert!(matches!(
            h.svc.resume(&a(), id).await,
            Err(ScheduleError::NotFound)
        ));
        assert!(matches!(
            h.svc.delete(&a(), id).await,
            Err(ScheduleError::NotFound)
        ));
        assert!(matches!(
            h.svc.run_now(&a(), id).await,
            Err(ScheduleError::NotFound)
        ));
    }
    let msg = ScheduleError::NotFound.to_string();
    assert!(
        !msg.contains(&b().to_string()),
        "must not leak the owner: {msg}"
    );

    // Pause B's schedule first, then try to resume it from A: still paused.
    h.svc.pause(&b(), sb).await.unwrap();
    assert!(matches!(
        h.svc.resume(&a(), sb).await,
        Err(ScheduleError::NotFound)
    ));
    assert!(h.store.schedule(&b(), sb).await.unwrap().unwrap().paused);
    h.svc.resume(&b(), sb).await.unwrap();

    h.clock.set(utc(2026, 1, 1, 11, 0));
    assert_eq!(h.scheduler.tick().await.unwrap().started, 1);
    h.scheduler.wait_idle().await;
    assert_eq!(h.executed_agents(), [b()]);
    assert_eq!(h.runs(&b(), sb).await.len(), 1);
}

/// Scenario 手動觸發: runs immediately (even when not due and even when
/// paused) without touching next_run_at or the paused flag; the scheduled
/// run still happens at its normal time.
#[tokio::test]
async fn manual_trigger_does_not_affect_next_run_or_pause_state() {
    let h = h().await;
    let id = h.add(&a(), "0 9 * * *", "UTC").await;
    let next = h.next(&a(), id).await;

    h.svc.run_now(&a(), id).await.unwrap();
    h.scheduler.wait_idle().await;
    assert_eq!(h.executed_agents().len(), 1);
    assert_eq!(h.next(&a(), id).await, next);

    h.svc.pause(&a(), id).await.unwrap();
    h.svc.run_now(&a(), id).await.unwrap();
    h.scheduler.wait_idle().await;
    assert_eq!(h.executed_agents().len(), 2);
    let s = h.store.schedule(&a(), id).await.unwrap().unwrap();
    assert!(s.paused, "manual run must not resume the schedule");
    assert_eq!(s.next_run_at, next);

    h.svc.resume(&a(), id).await.unwrap();
    h.clock.set(next);
    assert_eq!(h.scheduler.tick().await.unwrap().started, 1);
    h.scheduler.wait_idle().await;
    assert_eq!(h.executed_agents().len(), 3);
    assert_eq!(h.sent().len(), 3);
}

/// Deleted schedules never fire again and their ids become "not found".
#[tokio::test]
async fn deleted_schedule_never_fires() {
    let h = h().await;
    let id = h.add(&a(), "0 * * * *", "UTC").await;
    h.svc.delete(&a(), id).await.unwrap();
    h.clock.set(utc(2026, 1, 1, 11, 0));
    assert_eq!(h.scheduler.tick().await.unwrap().started, 0);
    assert_eq!(h.scheduler.startup().await.unwrap().caught_up, 0);
    assert!(matches!(
        h.svc.run_now(&a(), id).await,
        Err(ScheduleError::NotFound)
    ));
    assert!(matches!(
        h.svc.pause(&a(), id).await,
        Err(ScheduleError::NotFound)
    ));
    assert!(h.executed_agents().is_empty());
}

// ==================================== 停用 Agent — 停用後排程到期

/// Scenario 停用後排程到期: a disabled agent's due schedule is not executed
/// (neither by tick nor by restart catch-up) and its schedule and history are
/// kept, while an enabled agent's schedule at the same time runs normally.
#[tokio::test]
async fn disabled_agent_schedule_not_executed_history_kept_others_unaffected() {
    let store = Store::open_in_memory().await.unwrap();
    let before = build(Opts {
        store: Some(store.clone()),
        ..Opts::default()
    })
    .await;
    let sa = before.add(&a(), "0 * * * *", "UTC").await;
    let sb = before.add(&b(), "0 * * * *", "UTC").await;
    // Agent B has some run history from when it was enabled.
    before.svc.run_now(&b(), sb).await.unwrap();
    before.scheduler.wait_idle().await;
    assert_eq!(before.runs(&b(), sb).await.len(), 1);
    drop(before);

    let mut disabled_b = agent_spec("agent-b");
    disabled_b.disabled = true;
    let h = build(Opts {
        agents: vec![agent_spec("agent-a"), disabled_b],
        store: Some(store),
        now: utc(2026, 1, 1, 11, 0),
        ..Opts::default()
    })
    .await;
    h.scheduler.startup().await.unwrap();
    h.scheduler.tick().await.unwrap();
    h.clock.set(utc(2026, 1, 1, 12, 0));
    h.scheduler.tick().await.unwrap();
    h.scheduler.wait_idle().await;

    assert!(
        h.executed_agents().iter().all(|x| *x == a()),
        "disabled agent B must not run: {:?}",
        h.executed_agents()
    );
    assert!(
        !h.executed_agents().is_empty(),
        "enabled agent A still runs"
    );
    assert!(!h.runs(&a(), sa).await.is_empty());

    // B's schedule and history are retained.
    let schedule_b = h.store.schedule(&b(), sb).await.unwrap();
    assert!(schedule_b.is_some(), "schedule retained");
    let runs_b = h.runs(&b(), sb).await;
    assert_eq!(runs_b.len(), 1, "history retained, no new runs");
    assert_eq!(runs_b[0].status, RunStatus::Succeeded);
    assert_eq!(h.svc.list(&b()).await.unwrap().len(), 1);
    assert!(
        h.sent().iter().all(|(t, _)| !matches!(
            t,
            OutboundTarget::NewConversation { channel_key, .. } if channel_key == "chan-b"
        )),
        "nothing delivered for B"
    );
}

/// Documented decision: when a disabled agent is re-enabled (config change +
/// restart), the usual catch-up policy applies to its stale next_run_at —
/// a long-stale schedule is not executed and resumes its normal cadence.
#[tokio::test]
async fn re_enabled_agent_follows_catch_up_policy() {
    let store = Store::open_in_memory().await.unwrap();
    let mut disabled_a = agent_spec("agent-a");
    disabled_a.disabled = true;
    let first = build(Opts {
        store: Some(store.clone()),
        ..Opts::default()
    })
    .await;
    let id = first.add(&a(), "0 9 * * *", "UTC").await;
    drop(first);

    let disabled = build(Opts {
        agents: vec![disabled_a],
        store: Some(store.clone()),
        now: utc(2026, 1, 3, 12, 0),
        ..Opts::default()
    })
    .await;
    disabled.scheduler.startup().await.unwrap();
    disabled.scheduler.tick().await.unwrap();
    disabled.scheduler.wait_idle().await;
    assert!(disabled.executed_agents().is_empty());
    drop(disabled);

    // Re-enabled at 12:00, last missed 09:00 is 3h ago > 2h window.
    let h = restart(store, utc(2026, 1, 5, 12, 0), 2 * 3600).await;
    assert_eq!(h.scheduler.startup().await.unwrap().caught_up, 0);
    assert_eq!(h.scheduler.tick().await.unwrap().started, 0);
    h.scheduler.wait_idle().await;
    assert!(h.executed_agents().is_empty());
    assert_eq!(h.next(&a(), id).await, utc(2026, 1, 6, 9, 0));
}

// ============================================================ run loop

/// The loop keeps ticking at the configured interval: a schedule that only
/// becomes due after the loop started is picked up by a later tick.
#[tokio::test]
async fn run_loop_picks_up_schedules_that_become_due_later() {
    let h = build(Opts {
        settings: SchedulerSettings {
            tick_interval: StdDuration::from_millis(20),
            ..settings()
        },
        ..Opts::default()
    })
    .await;
    let id = h.add(&a(), "0 * * * *", "UTC").await;
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let s = h.scheduler.clone();
    let task = tokio::spawn(async move {
        s.run(async {
            rx.await.ok();
        })
        .await;
    });
    tokio::time::sleep(StdDuration::from_millis(100)).await;
    assert!(h.runs(&a(), id).await.is_empty(), "not due yet");

    h.clock.set(utc(2026, 1, 1, 11, 0));
    let mut ran = false;
    for _ in 0..100 {
        if !h.runs(&a(), id).await.is_empty() {
            ran = true;
            break;
        }
        tokio::time::sleep(StdDuration::from_millis(10)).await;
    }
    tx.send(()).unwrap();
    task.await.unwrap();
    h.scheduler.wait_idle().await;
    assert!(ran, "a later tick must run the due schedule");
    assert_eq!(h.runs(&a(), id).await.len(), 1);
}
