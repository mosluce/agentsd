//! agent-schedules: shared validation and actors (spec 建立排程 / 管理排程),
//! proposals (排程提案與核准) and direct-message delivery (以私訊送達).

mod common;

use std::sync::Arc;
use std::time::Duration as StdDuration;

use agents_core::channel::OutboundTarget;
use agents_core::testing::{FakeChannel, TEST_TENANT_ID, agent_spec};
use agents_core::{AgentId, AgentKey, AgentSpec, TenantId};
use agents_scheduler::{
    Actor, DecisionSource, MAX_SCHEDULES_PER_AGENT, ManualClock, NewScheduleRequest, ProposalEvent,
    ProposalOutcome, ScheduleChange, ScheduleChanges, ScheduleDelivery, ScheduleDraftInput,
    ScheduleError, ScheduleService, ScheduleStatus, Scheduler, SchedulerDeps, SchedulerSettings,
    failure_text,
};
use agents_store::{
    DeliveryStatus, ProposalFailure, ProposalKind, ProposalOrigin, ProposalStatus, RunStatus,
    ScheduleId, Store, TenantStore,
};
use chrono::{DateTime, Duration, TimeZone, Utc};
use common::FakeRunner;
use tokio::sync::broadcast;

const ADMIN: &str = "100";
const ALICE: &str = "200";
const BOB: &str = "300";

struct H {
    store: Store,
    runner: Arc<FakeRunner>,
    channel: Arc<FakeChannel>,
    clock: Arc<ManualClock>,
    scheduler: Scheduler,
    svc: ScheduleService,
    events: broadcast::Receiver<ProposalEvent>,
}

fn a() -> AgentId {
    AgentId::new("agent-a").unwrap()
}

fn b() -> AgentId {
    AgentId::new("agent-b").unwrap()
}

/// Thursday 2026-01-01 10:30 UTC.
fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 10, 30, 0).unwrap()
}

fn other_tenant_agent() -> AgentSpec {
    let mut s = agent_spec("agent-a");
    s.tenant_id = TenantId::random();
    s.key = AgentKey::derive(s.tenant_id, &s.id);
    s
}

/// `agent-a` is bound to `chan-a`, `agent-b` to `chan-b`; another tenant's
/// `agent-a` is bound to `chan-x`.
async fn h() -> H {
    let foreign = other_tenant_agent();
    let agents = vec![
        agent_spec("agent-a"),
        agent_spec("agent-b"),
        foreign.clone(),
    ];
    let store = Store::open_in_memory().await.unwrap();
    agents_store::testing::register_test_agents(&store, &agents)
        .await
        .unwrap();
    for (agent, channel) in [
        (&agents[0], "chan-a"),
        (&agents[1], "chan-b"),
        (&foreign, "chan-x"),
    ] {
        store
            .tenant(agent.tenant_id)
            .bind_channel(FakeChannel::KIND, channel, agent.key, ADMIN)
            .await
            .unwrap();
    }
    let runner = Arc::new(FakeRunner::default());
    let channel = Arc::new(FakeChannel::default());
    let clock = Arc::new(ManualClock::new(t0()));
    let scheduler = Scheduler::new(SchedulerDeps {
        store: store.clone(),
        runner: runner.clone(),
        channels: Arc::new(agents_core::channel::SharedChannels::new(vec![
            channel.clone(),
        ])),
        agents: Arc::new(agents_scheduler::StaticAgents::new(agents)),
        clock: clock.clone(),
        gate: Arc::new(agents_scheduler::AllowAll),
        settings: SchedulerSettings {
            tick_interval: StdDuration::from_secs(15),
            min_interval: StdDuration::from_secs(300),
            catch_up_window: StdDuration::from_secs(3600),
            run_timeout: StdDuration::from_secs(5),
        },
    });
    let events = scheduler.proposal_events();
    let svc = scheduler.service(TEST_TENANT_ID);
    H {
        store,
        runner,
        channel,
        clock,
        scheduler,
        svc,
        events,
    }
}

fn member(user: &str) -> Actor {
    Actor::Member(user.into())
}

fn agent_run(requester: &str) -> Actor {
    Actor::Agent {
        run_id: "run-1".into(),
        requester: requester.into(),
    }
}

fn to_channel(channel: &str) -> ScheduleDelivery {
    ScheduleDelivery::channel(FakeChannel::KIND, channel)
}

fn to_dm(user: &str) -> ScheduleDelivery {
    ScheduleDelivery::direct_message(FakeChannel::KIND, user)
}

fn draft(cron: &str, delivery: ScheduleDelivery) -> ScheduleDraftInput {
    ScheduleDraftInput {
        cron: cron.into(),
        timezone: "Asia/Taipei".into(),
        prompt: "整理新聞".into(),
        delivery,
    }
}

fn origin() -> ProposalOrigin {
    ProposalOrigin {
        guild_id: Some("g1".into()),
        channel_id: Some("chan-a".into()),
        thread_id: Some("thread-1".into()),
        channel_kind: None,
    }
}

impl H {
    fn tenant(&self) -> TenantStore {
        self.store.tenant(TEST_TENANT_ID)
    }

    fn key(&self, agent: &AgentId) -> AgentKey {
        AgentKey::derive(TEST_TENANT_ID, agent)
    }

    async fn create(&self, agent: &AgentId, delivery: ScheduleDelivery) -> ScheduleId {
        self.svc
            .create(agent, &member(ADMIN), draft("0 9 * * *", delivery))
            .await
            .unwrap()
            .id
    }

    async fn propose_create(
        &self,
        requester: &str,
    ) -> Result<agents_store::ScheduleProposal, ScheduleError> {
        self.svc
            .propose(
                &a(),
                &agent_run(requester),
                ScheduleChange::Create(draft("0 9 * * *", to_dm(requester))),
                origin(),
            )
            .await
    }

    fn next_event(&mut self) -> ProposalEvent {
        self.events.try_recv().expect("a proposal event")
    }

    fn no_event(&mut self) {
        assert!(self.events.try_recv().is_err(), "unexpected proposal event");
    }
}

// ================================================================ 建立排程

#[tokio::test]
async fn console_create_on_bound_channel_reports_next_run() {
    let h = h().await;
    let created = h
        .svc
        .create(
            &a(),
            &member(ADMIN),
            draft("0 9 * * 1-5", to_channel("chan-a")),
        )
        .await
        .unwrap();
    // Thursday 18:30 Taipei → Friday 09:00 Taipei.
    assert_eq!(
        created.next_run_at.to_rfc3339(),
        "2026-01-02T09:00:00+08:00"
    );
    let info = h.svc.get(&a(), created.id).await.unwrap();
    assert_eq!(info.delivery, to_channel("chan-a"));
    assert_eq!(info.created_by, ADMIN);
    assert_eq!(info.status, ScheduleStatus::Active);
    assert_eq!(info.last_run, None);
}

#[tokio::test]
async fn create_rejects_invalid_cron_time_zone_and_short_interval() {
    let h = h().await;
    let actor = member(ADMIN);
    let err = h
        .svc
        .create(&a(), &actor, draft("every day", to_channel("chan-a")))
        .await
        .unwrap_err();
    assert!(matches!(err, ScheduleError::InvalidCron { .. }), "{err:?}");
    let mut bad_tz = draft("0 9 * * *", to_channel("chan-a"));
    bad_tz.timezone = "Mars/Olympus".into();
    assert!(matches!(
        h.svc.create(&a(), &actor, bad_tz).await,
        Err(ScheduleError::UnknownTimeZone(_))
    ));
    let err = h
        .svc
        .create(&a(), &actor, draft("* * * * *", to_channel("chan-a")))
        .await
        .unwrap_err();
    assert!(
        matches!(err, ScheduleError::IntervalTooShort { min_secs: 300, .. }),
        "{err:?}"
    );
    assert!(err.to_string().contains("5m"), "{err}");
    assert!(h.svc.list(&a()).await.unwrap().is_empty());
}

#[tokio::test]
async fn delivery_must_be_a_channel_bound_to_the_agent_in_this_tenant() {
    let h = h().await;
    for channel in ["chan-b", "chan-x", "nope"] {
        let err = h
            .svc
            .create(
                &a(),
                &member(ADMIN),
                draft("0 9 * * *", to_channel(channel)),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, ScheduleError::ChannelNotBound),
            "{channel}: {err:?}"
        );
    }
    assert!(h.svc.list(&a()).await.unwrap().is_empty());
    // `/schedule add` in an unbound channel is refused the same way.
    let err = h
        .svc
        .add(
            &a(),
            NewScheduleRequest {
                channel_kind: FakeChannel::KIND.into(),
                channel_key: "chan-b".into(),
                cron: "0 9 * * *".into(),
                timezone: "UTC".into(),
                prompt: "p".into(),
                created_by: ADMIN.into(),
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ScheduleError::ChannelNotBound), "{err:?}");
}

#[tokio::test]
async fn direct_message_only_to_the_member_creating_it() {
    let h = h().await;
    let id = h.create(&a(), to_dm(ADMIN)).await;
    let info = h.svc.get(&a(), id).await.unwrap();
    assert_eq!(info.channel_kind, "fake_dm");
    assert_eq!(info.channel_key, ADMIN);
    let err = h
        .svc
        .create(&a(), &member(ADMIN), draft("0 9 * * *", to_dm(ALICE)))
        .await
        .unwrap_err();
    assert!(matches!(err, ScheduleError::RecipientNotAllowed), "{err:?}");
}

#[tokio::test]
async fn limit_of_ten_counts_pending_proposals() {
    let h = h().await;
    for _ in 0..MAX_SCHEDULES_PER_AGENT - 2 {
        h.create(&a(), to_channel("chan-a")).await;
    }
    h.propose_create(ALICE).await.unwrap();
    h.create(&a(), to_channel("chan-a")).await;
    // 9 schedules + 1 pending proposal = 10.
    let err = h
        .svc
        .create(
            &a(),
            &member(ADMIN),
            draft("0 9 * * *", to_channel("chan-a")),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, ScheduleError::LimitReached { max: 10 }),
        "{err:?}"
    );
    assert!(err.to_string().contains("10"), "{err}");
    let err = h.propose_create(ALICE).await.unwrap_err();
    assert!(matches!(err, ScheduleError::LimitReached { .. }), "{err:?}");
    // Other agents are not affected.
    h.create(&b(), to_channel("chan-b")).await;
}

// ================================================================ 管理排程

#[tokio::test]
async fn update_recomputes_next_run_and_records_the_actor() {
    let h = h().await;
    let id = h.create(&a(), to_channel("chan-a")).await;
    let before = h.svc.get(&a(), id).await.unwrap();
    assert_eq!(before.next_run_at.to_rfc3339(), "2026-01-02T09:00:00+08:00");
    let after = h
        .svc
        .update(
            &a(),
            &member(BOB),
            id,
            ScheduleChanges {
                cron: Some("0 8 * * *".into()),
                ..ScheduleChanges::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(after.cron, "0 8 * * *");
    assert_eq!(after.next_run_at.to_rfc3339(), "2026-01-02T08:00:00+08:00");
    assert_eq!(after.prompt, before.prompt);
    let audit = h
        .tenant()
        .schedule_audit(h.key(&a()), id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(audit.changed_by.user_id, BOB);
    assert_eq!(audit.changed_by.via_run, None);

    // Invalid changes are refused and leave the schedule as it was.
    let err = h
        .svc
        .update(
            &a(),
            &member(BOB),
            id,
            ScheduleChanges {
                delivery: Some(to_channel("chan-b")),
                ..ScheduleChanges::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ScheduleError::ChannelNotBound), "{err:?}");
    let err = h
        .svc
        .update(
            &a(),
            &member(BOB),
            id,
            ScheduleChanges {
                delivery: Some(to_dm(ALICE)),
                ..ScheduleChanges::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ScheduleError::RecipientNotAllowed), "{err:?}");
    assert_eq!(h.svc.get(&a(), id).await.unwrap().cron, "0 8 * * *");
}

#[tokio::test]
async fn operations_on_another_agents_schedule_are_not_found() {
    let h = h().await;
    let theirs = h.create(&b(), to_channel("chan-b")).await;
    let actor = member(ADMIN);
    assert!(matches!(
        h.svc.delete_by(&a(), &actor, theirs).await,
        Err(ScheduleError::NotFound)
    ));
    assert!(matches!(
        h.svc
            .update(
                &a(),
                &actor,
                theirs,
                ScheduleChanges {
                    cron: Some("0 8 * * *".into()),
                    ..ScheduleChanges::default()
                }
            )
            .await,
        Err(ScheduleError::NotFound)
    ));
    assert!(matches!(
        h.svc.pause_by(&a(), &agent_run(ALICE), theirs).await,
        Err(ScheduleError::NotFound)
    ));
    assert!(matches!(
        h.svc.get(&a(), theirs).await,
        Err(ScheduleError::NotFound)
    ));
    assert!(h.svc.list(&a()).await.unwrap().is_empty());
    assert_eq!(h.svc.list(&b()).await.unwrap().len(), 1);
    // Another tenant's service does not know the agent at all.
    let other = h.scheduler.service(TenantId::random());
    assert!(matches!(
        other.list(&b()).await,
        Err(ScheduleError::UnknownAgent(_))
    ));
}

#[tokio::test]
async fn agents_may_pause_but_not_change_trigger_resume_or_delete_directly() {
    let h = h().await;
    let id = h.create(&a(), to_channel("chan-a")).await;
    let agent = agent_run(ALICE);
    assert!(matches!(
        h.svc
            .create(&a(), &agent, draft("0 9 * * *", to_dm(ALICE)))
            .await,
        Err(ScheduleError::AgentNotAllowed)
    ));
    assert!(matches!(
        h.svc
            .update(
                &a(),
                &agent,
                id,
                ScheduleChanges {
                    prompt: Some("x".into()),
                    ..ScheduleChanges::default()
                }
            )
            .await,
        Err(ScheduleError::AgentNotAllowed)
    ));
    assert!(matches!(
        h.svc.run_now_by(&a(), &agent, id).await,
        Err(ScheduleError::AgentNotAllowed)
    ));
    assert!(matches!(
        h.svc.delete_by(&a(), &agent, id).await,
        Err(ScheduleError::AgentNotAllowed)
    ));
    assert!(matches!(
        h.svc.resume_by(&a(), &agent, id).await,
        Err(ScheduleError::AgentNotAllowed)
    ));
    assert!(h.runner.executed_agents().is_empty());

    h.svc.pause_by(&a(), &agent, id).await.unwrap();
    assert_eq!(
        h.svc.get(&a(), id).await.unwrap().status,
        ScheduleStatus::Paused
    );
    let audit = h
        .tenant()
        .schedule_audit(h.key(&a()), id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(audit.changed_by.user_id, ALICE);
    assert_eq!(audit.changed_by.via_run.as_deref(), Some("run-1"));

    let next = h.svc.resume_by(&a(), &member(ADMIN), id).await.unwrap();
    assert_eq!(next.to_rfc3339(), "2026-01-02T09:00:00+08:00");
    assert_eq!(
        h.svc.get(&a(), id).await.unwrap().status,
        ScheduleStatus::Active
    );
}

#[tokio::test]
async fn list_shows_last_run_with_delivery_failure() {
    let h = h().await;
    let id = h.create(&a(), to_dm(ADMIN)).await;
    h.channel
        .fail_direct_messages(Some("Cannot send messages to this user (50007)"));
    h.svc.run_now_by(&a(), &member(ADMIN), id).await.unwrap();
    h.scheduler.wait_idle().await;
    let list = h.svc.list(&a()).await.unwrap();
    let last = list[0].last_run.clone().expect("last run");
    assert_eq!(
        last.delivery,
        Some(DeliveryStatus::Failed {
            error: "channel error: Cannot send messages to this user (50007)".into()
        })
    );
    assert_eq!(list[0].status, ScheduleStatus::Active);
}

// ======================================================= 排程提案與核准

#[tokio::test]
async fn approving_a_create_proposal_creates_the_schedule() {
    let mut h = h().await;
    let p = h.propose_create(ALICE).await.unwrap();
    assert_eq!(p.kind, ProposalKind::Create);
    assert_eq!(p.status, ProposalStatus::Pending);
    assert_eq!(p.requested_by, ALICE);
    assert_eq!(p.requested_via_run, "run-1");
    assert_eq!(p.origin, origin());
    assert_eq!(p.expires_at, t0() + Duration::hours(24));
    let draft_settings = p.payload.draft.clone().unwrap();
    assert_eq!(draft_settings.channel_kind, "fake_dm");
    assert_eq!(draft_settings.channel_key, ALICE);
    // Nothing is scheduled while pending.
    assert!(h.svc.list(&a()).await.unwrap().is_empty());
    assert_eq!(
        h.svc.pending_proposals(Some(&a())).await.unwrap(),
        vec![p.clone()]
    );
    assert_eq!(h.svc.count_pending_proposals().await.unwrap(), 1);
    h.svc.set_proposal_card(p.id, "card-1").await.unwrap();
    h.no_event();

    let outcome = h
        .svc
        .approve(p.id, ADMIN, DecisionSource::Discord)
        .await
        .unwrap();
    let ProposalOutcome::Approved {
        proposal,
        next_run_at,
    } = outcome
    else {
        panic!("{outcome:?}")
    };
    assert_eq!(proposal.status, ProposalStatus::Approved);
    assert_eq!(proposal.decided_by.as_deref(), Some(ADMIN));
    assert_eq!(proposal.decided_at, Some(t0()));
    let next = next_run_at.unwrap();
    assert_eq!(next.to_rfc3339(), "2026-01-02T09:00:00+08:00");

    // The same schedule a member would have created, for the requester.
    let schedules = h.svc.list(&a()).await.unwrap();
    assert_eq!(schedules.len(), 1);
    let s = &schedules[0];
    assert_eq!(Some(s.id), proposal.result_schedule);
    assert_eq!(s.delivery, to_dm(ALICE));
    assert_eq!(s.created_by, ALICE);
    assert_eq!(s.next_run_at, next);

    // The decision is broadcast with the origin thread and card.
    let e = h.next_event();
    assert_eq!(e.tenant_id, TEST_TENANT_ID);
    assert_eq!(e.agent, a());
    assert_eq!(e.source, DecisionSource::Discord);
    assert_eq!(e.next_run_at, Some(next));
    assert_eq!(e.proposal.origin.thread_id.as_deref(), Some("thread-1"));
    assert_eq!(e.proposal.card_message_id.as_deref(), Some("card-1"));
    assert!(h.svc.pending_proposals(None).await.unwrap().is_empty());

    // A second decision (e.g. the button after a console approval) only
    // reports the final state.
    let again = h
        .svc
        .reject(p.id, BOB, DecisionSource::Discord)
        .await
        .unwrap();
    assert!(
        matches!(&again, ProposalOutcome::AlreadyClosed(p) if p.status == ProposalStatus::Approved),
        "{again:?}"
    );
    h.no_event();
    assert_eq!(h.svc.list(&a()).await.unwrap().len(), 1);
}

#[tokio::test]
async fn rejecting_changes_nothing_and_is_broadcast() {
    let mut h = h().await;
    let id = h.create(&a(), to_channel("chan-a")).await;
    let p = h
        .svc
        .propose(
            &a(),
            &agent_run(ALICE),
            ScheduleChange::Delete { id },
            origin(),
        )
        .await
        .unwrap();
    let outcome = h
        .svc
        .reject(p.id, ADMIN, DecisionSource::Console)
        .await
        .unwrap();
    assert!(
        matches!(&outcome, ProposalOutcome::Rejected(p) if p.decided_by.as_deref() == Some(ADMIN)),
        "{outcome:?}"
    );
    assert!(h.svc.get(&a(), id).await.is_ok());
    let e = h.next_event();
    assert_eq!(e.source, DecisionSource::Console);
    assert_eq!(e.proposal.status, ProposalStatus::Rejected);
    assert_eq!(e.next_run_at, None);
    // Approving afterwards does nothing.
    let late = h
        .svc
        .approve(p.id, ADMIN, DecisionSource::Discord)
        .await
        .unwrap();
    assert!(matches!(late, ProposalOutcome::AlreadyClosed(_)));
    assert!(h.svc.get(&a(), id).await.is_ok());
}

#[tokio::test]
async fn proposals_expire_after_24_hours_via_the_tick() {
    let mut h = h().await;
    let p = h.propose_create(ALICE).await.unwrap();
    h.clock.set(t0() + Duration::hours(23));
    assert_eq!(h.scheduler.tick().await.unwrap().proposals_expired, 0);
    h.no_event();
    h.clock.set(t0() + Duration::hours(24));
    assert_eq!(h.scheduler.tick().await.unwrap().proposals_expired, 1);
    let e = h.next_event();
    assert_eq!(e.source, DecisionSource::Expiry);
    assert_eq!(e.proposal.id, p.id);
    assert_eq!(e.proposal.status, ProposalStatus::Expired);
    assert_eq!(e.proposal.origin.thread_id.as_deref(), Some("thread-1"));

    let late = h
        .svc
        .approve(p.id, ADMIN, DecisionSource::Discord)
        .await
        .unwrap();
    assert!(
        matches!(&late, ProposalOutcome::AlreadyClosed(p) if p.status == ProposalStatus::Expired),
        "{late:?}"
    );
    assert!(h.svc.list(&a()).await.unwrap().is_empty());
    // History keeps it.
    let history = h.svc.proposal_history(Some(&a()), t0(), 30).await.unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].status, ProposalStatus::Expired);
    // An expired proposal no longer takes a slot.
    assert_eq!(
        h.tenant()
            .schedule_slots_used(h.key(&a()), t0() + Duration::hours(24))
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn approving_after_expiry_before_the_sweep_expires_it() {
    let mut h = h().await;
    let p = h.propose_create(ALICE).await.unwrap();
    h.clock.set(t0() + Duration::hours(25));
    let outcome = h
        .svc
        .approve(p.id, ADMIN, DecisionSource::Console)
        .await
        .unwrap();
    assert!(
        matches!(outcome, ProposalOutcome::Expired(_)),
        "{outcome:?}"
    );
    assert!(h.svc.list(&a()).await.unwrap().is_empty());
    assert_eq!(h.next_event().source, DecisionSource::Expiry);
    // The sweep does not report it twice.
    assert_eq!(h.scheduler.tick().await.unwrap().proposals_expired, 0);
    h.no_event();
}

#[tokio::test]
async fn approval_fails_when_target_was_deleted_or_limit_reached() {
    let mut h = h().await;
    let id = h.create(&a(), to_channel("chan-a")).await;
    let update = h
        .svc
        .propose(
            &a(),
            &agent_run(ALICE),
            ScheduleChange::Update {
                id,
                changes: ScheduleChanges {
                    cron: Some("0 8 * * *".into()),
                    ..ScheduleChanges::default()
                },
            },
            origin(),
        )
        .await
        .unwrap();
    h.svc.delete_by(&a(), &member(ADMIN), id).await.unwrap();
    let outcome = h
        .svc
        .approve(update.id, ADMIN, DecisionSource::Discord)
        .await
        .unwrap();
    let ProposalOutcome::Failed(p) = &outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!(p.failure, Some(ProposalFailure::TargetMissing));
    assert_eq!(
        failure_text(ProposalFailure::TargetMissing),
        "the schedule no longer exists"
    );
    assert_eq!(h.next_event().proposal.status, ProposalStatus::Failed);
    assert!(h.svc.list(&a()).await.unwrap().is_empty());

    // Limit: the proposal fit when made, but admins filled the slots since.
    for _ in 0..MAX_SCHEDULES_PER_AGENT - 1 {
        h.create(&a(), to_channel("chan-a")).await;
    }
    let create = h.propose_create(ALICE).await.unwrap();
    // Simulate a write that bypassed the limit (e.g. a concurrent creation).
    h.tenant()
        .create_schedule(
            h.key(&a()),
            agents_store::NewSchedule {
                cron: "0 9 * * *".into(),
                timezone: "UTC".into(),
                prompt: "p".into(),
                channel_kind: FakeChannel::KIND.into(),
                channel_key: "chan-a".into(),
                next_run_at: t0(),
                created_by: ADMIN.into(),
            },
        )
        .await
        .unwrap();
    let outcome = h
        .svc
        .approve(create.id, ADMIN, DecisionSource::Console)
        .await
        .unwrap();
    assert!(
        matches!(&outcome, ProposalOutcome::Failed(p) if p.failure == Some(ProposalFailure::LimitReached)),
        "{outcome:?}"
    );
    assert_eq!(
        h.svc.list(&a()).await.unwrap().len(),
        MAX_SCHEDULES_PER_AGENT as usize
    );
}

#[tokio::test]
async fn update_proposal_shows_before_and_after_and_applies() {
    let mut h = h().await;
    let id = h.create(&a(), to_channel("chan-a")).await;
    let p = h
        .svc
        .propose(
            &a(),
            &agent_run(ALICE),
            ScheduleChange::Update {
                id,
                changes: ScheduleChanges {
                    cron: Some("0 8 * * *".into()),
                    ..ScheduleChanges::default()
                },
            },
            origin(),
        )
        .await
        .unwrap();
    assert_eq!(p.kind, ProposalKind::Update);
    assert_eq!(p.target, Some(id));
    assert_eq!(
        p.payload.before.as_ref().unwrap().settings.cron,
        "0 9 * * *"
    );
    assert_eq!(p.payload.draft.as_ref().unwrap().cron, "0 8 * * *");
    // Same destination: unchanged, even though it is not the requester's DM.
    assert_eq!(p.payload.draft.as_ref().unwrap().channel_key, "chan-a");
    // Nothing changes until approved.
    assert_eq!(h.svc.get(&a(), id).await.unwrap().cron, "0 9 * * *");

    let outcome = h
        .svc
        .approve(p.id, ADMIN, DecisionSource::Discord)
        .await
        .unwrap();
    let ProposalOutcome::Approved { next_run_at, .. } = outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!(
        next_run_at.unwrap().to_rfc3339(),
        "2026-01-02T08:00:00+08:00"
    );
    let s = h.svc.get(&a(), id).await.unwrap();
    assert_eq!(s.cron, "0 8 * * *");
    assert_eq!(s.next_run_at.to_rfc3339(), "2026-01-02T08:00:00+08:00");
    let audit = h
        .tenant()
        .schedule_audit(h.key(&a()), id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(audit.changed_by.user_id, ALICE);
    h.next_event();
}

#[tokio::test]
async fn resume_and_delete_proposals_apply_when_approved() {
    let h = h().await;
    let id = h.create(&a(), to_channel("chan-a")).await;
    let alice = agent_run(ALICE);
    // Resume only for paused schedules.
    assert!(matches!(
        h.svc
            .propose(&a(), &alice, ScheduleChange::Resume { id }, origin())
            .await,
        Err(ScheduleError::NotPaused)
    ));
    h.svc.pause_by(&a(), &alice, id).await.unwrap();
    h.clock.set(t0() + Duration::days(2));
    let resume = h
        .svc
        .propose(&a(), &alice, ScheduleChange::Resume { id }, origin())
        .await
        .unwrap();
    let outcome = h
        .svc
        .approve(resume.id, ADMIN, DecisionSource::Console)
        .await
        .unwrap();
    let ProposalOutcome::Approved { next_run_at, .. } = outcome else {
        panic!("{outcome:?}")
    };
    // Recomputed from now (Saturday 18:30 Taipei → Sunday 09:00).
    assert_eq!(
        next_run_at.unwrap().to_rfc3339(),
        "2026-01-04T09:00:00+08:00"
    );
    assert_eq!(
        h.svc.get(&a(), id).await.unwrap().status,
        ScheduleStatus::Active
    );

    let delete = h
        .svc
        .propose(&a(), &alice, ScheduleChange::Delete { id }, origin())
        .await
        .unwrap();
    assert_eq!(
        delete.payload.before.as_ref().unwrap().settings.channel_key,
        "chan-a"
    );
    assert!(delete.payload.draft.is_none());
    h.svc
        .approve(delete.id, ADMIN, DecisionSource::Console)
        .await
        .unwrap();
    assert!(matches!(
        h.svc.get(&a(), id).await,
        Err(ScheduleError::NotFound)
    ));
}

#[tokio::test]
async fn invalid_proposals_are_refused_without_a_record() {
    let h = h().await;
    let alice = agent_run(ALICE);
    let short = h
        .svc
        .propose(
            &a(),
            &alice,
            ScheduleChange::Create(draft("* * * * *", to_dm(ALICE))),
            origin(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(short, ScheduleError::IntervalTooShort { .. }),
        "{short:?}"
    );
    // The model cannot pick another recipient.
    let other = h
        .svc
        .propose(
            &a(),
            &alice,
            ScheduleChange::Create(draft("0 9 * * *", to_dm(BOB))),
            origin(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(other, ScheduleError::RecipientNotAllowed),
        "{other:?}"
    );
    let unbound = h
        .svc
        .propose(
            &a(),
            &alice,
            ScheduleChange::Create(draft("0 9 * * *", to_channel("chan-b"))),
            origin(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(unbound, ScheduleError::ChannelNotBound),
        "{unbound:?}"
    );
    let id = h.create(&a(), to_channel("chan-a")).await;
    let noop = h
        .svc
        .propose(
            &a(),
            &alice,
            ScheduleChange::Update {
                id,
                changes: ScheduleChanges {
                    cron: Some("0 9 * * *".into()),
                    ..ScheduleChanges::default()
                },
            },
            origin(),
        )
        .await
        .unwrap_err();
    assert!(matches!(noop, ScheduleError::NothingToChange), "{noop:?}");
    // Members change schedules directly instead.
    assert!(matches!(
        h.svc
            .propose(
                &a(),
                &member(ADMIN),
                ScheduleChange::Create(draft("0 9 * * *", to_dm(ADMIN))),
                origin()
            )
            .await,
        Err(ScheduleError::MemberCannotPropose)
    ));
    assert!(h.svc.pending_proposals(None).await.unwrap().is_empty());
}

#[tokio::test]
async fn proposals_are_scoped_to_tenant_and_agent() {
    let h = h().await;
    let p = h.propose_create(ALICE).await.unwrap();
    // Another agent's proposals in the same tenant.
    assert!(
        h.svc
            .pending_proposals(Some(&b()))
            .await
            .unwrap()
            .is_empty()
    );
    // A proposal for another agent's schedule is not possible.
    let theirs = h.create(&b(), to_channel("chan-b")).await;
    assert!(matches!(
        h.svc
            .propose(
                &a(),
                &agent_run(ALICE),
                ScheduleChange::Delete { id: theirs },
                origin()
            )
            .await,
        Err(ScheduleError::NotFound)
    ));
    // Another tenant cannot see or decide the proposal.
    let foreign = other_tenant_agent();
    let other = h.scheduler.service(foreign.tenant_id);
    assert!(matches!(
        other.proposal(p.id).await,
        Err(ScheduleError::ProposalNotFound)
    ));
    assert!(matches!(
        other.approve(p.id, ADMIN, DecisionSource::Console).await,
        Err(ScheduleError::ProposalNotFound)
    ));
    assert!(matches!(
        other.reject(p.id, ADMIN, DecisionSource::Console).await,
        Err(ScheduleError::ProposalNotFound)
    ));
    assert!(matches!(
        other.set_proposal_card(p.id, "m").await,
        Err(ScheduleError::ProposalNotFound)
    ));
    assert_eq!(other.count_pending_proposals().await.unwrap(), 0);
    assert!(matches!(
        ScheduleService::parse_proposal_id("garbage"),
        Err(ScheduleError::ProposalNotFound)
    ));
    assert_eq!(
        h.svc.proposal(p.id).await.unwrap().status,
        ProposalStatus::Pending
    );
    assert_eq!(h.svc.proposal_agent(&p), Some(a()));
}

// ======================================================= 以私訊送達 (1.4)

#[tokio::test]
async fn direct_message_result_is_sent_to_the_recipient() {
    let h = h().await;
    let id = h.create(&a(), to_dm(ADMIN)).await;
    h.clock
        .set(Utc.with_ymd_and_hms(2026, 1, 2, 1, 0, 0).unwrap());
    assert_eq!(h.scheduler.tick().await.unwrap().started, 1);
    h.scheduler.wait_idle().await;

    let sent = h.channel.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].0,
        OutboundTarget::DirectMessage {
            channel_kind: FakeChannel::KIND.into(),
            user_id: ADMIN.into()
        }
    );
    // Labelled with the schedule.
    assert!(
        sent[0].1.text.contains(&id.to_string()),
        "{}",
        sent[0].1.text
    );
    // Replies to a DM are not continued as a conversation.
    assert!(h.runner.delivered.lock().unwrap().is_empty());
    let run = &h.svc.runs(&a(), id, 1).await.unwrap()[0];
    assert_eq!(run.status, RunStatus::Succeeded);
    assert_eq!(run.delivery, Some(DeliveryStatus::Delivered));
}

#[tokio::test]
async fn failed_direct_message_is_recorded_and_never_redirected() {
    let h = h().await;
    let id = h.create(&a(), to_dm(ADMIN)).await;
    h.channel.fail_direct_messages(Some(
        "discord send message failed: Cannot send messages to this user",
    ));
    h.clock
        .set(Utc.with_ymd_and_hms(2026, 1, 2, 1, 0, 0).unwrap());
    h.scheduler.tick().await.unwrap();
    h.scheduler.wait_idle().await;

    // Nothing was posted anywhere else.
    assert!(h.channel.sent.lock().unwrap().is_empty());
    let run = &h.svc.runs(&a(), id, 1).await.unwrap()[0];
    let Some(DeliveryStatus::Failed { error }) = &run.delivery else {
        panic!("{run:?}")
    };
    assert!(error.contains("Cannot send messages"), "{error}");
    assert_eq!(run.status, RunStatus::Failed);
    assert!(run.detail.contains("delivery failed"), "{}", run.detail);

    // The schedule stays enabled and fires again; this time it gets through.
    let info = h.svc.get(&a(), id).await.unwrap();
    assert_eq!(info.status, ScheduleStatus::Active);
    assert_eq!(info.next_run_at.to_rfc3339(), "2026-01-03T09:00:00+08:00");
    h.channel.fail_direct_messages(None);
    h.clock
        .set(Utc.with_ymd_and_hms(2026, 1, 3, 1, 0, 0).unwrap());
    assert_eq!(h.scheduler.tick().await.unwrap().started, 1);
    h.scheduler.wait_idle().await;
    let run = &h.svc.runs(&a(), id, 1).await.unwrap()[0];
    assert_eq!(run.delivery, Some(DeliveryStatus::Delivered));
}

#[tokio::test]
async fn channel_results_record_delivery_too() {
    let h = h().await;
    let id = h.create(&a(), to_channel("chan-a")).await;
    h.svc.run_now_by(&a(), &member(ADMIN), id).await.unwrap();
    h.scheduler.wait_idle().await;
    let run = &h.svc.runs(&a(), id, 1).await.unwrap()[0];
    assert_eq!(run.delivery, Some(DeliveryStatus::Delivered));
    assert_eq!(h.runner.delivered.lock().unwrap().len(), 1);
}
