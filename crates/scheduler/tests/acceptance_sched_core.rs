//! Acceptance (agent-schedules, track "core", round 1): black-box checks of
//! the shared schedule validation, actors, proposals and direct-message
//! delivery against the spec (建立排程, 管理排程, 排程執行與結果遞送,
//! 排程提案與核准) and design D1-D3.
//!
//! Written independently of the implementation's own tests; everything goes
//! through the public `agents_scheduler` / `agents_store` APIs.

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
};
use agents_store::{
    DeliveryStatus, NewSchedule, ProposalFailure, ProposalOrigin, ProposalStatus, ScheduleId,
    ScheduleProposal, Store, TenantStore,
};
use chrono::{DateTime, Duration, TimeZone, Utc};
use common::FakeRunner;
use tokio::sync::broadcast;

const ADMIN: &str = "1001";
const ALICE: &str = "2002";
const MALLORY: &str = "3003";

struct Env {
    store: Store,
    runner: Arc<FakeRunner>,
    channel: Arc<FakeChannel>,
    clock: Arc<ManualClock>,
    scheduler: Scheduler,
    svc: ScheduleService,
    foreign: AgentSpec,
    events: broadcast::Receiver<ProposalEvent>,
}

fn agent_a() -> AgentId {
    AgentId::new("alpha").unwrap()
}

fn agent_b() -> AgentId {
    AgentId::new("beta").unwrap()
}

/// Monday 2026-03-02 03:00 UTC (11:00 in Asia/Taipei).
fn start() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 3, 2, 3, 0, 0).unwrap()
}

/// Tenant T has `alpha` (bound to `ch-alpha`) and `beta` (bound to
/// `ch-beta`); another tenant has its own `alpha` bound to `ch-foreign`.
async fn env() -> Env {
    let mut foreign = agent_spec("alpha");
    foreign.tenant_id = TenantId::random();
    foreign.key = AgentKey::derive(foreign.tenant_id, &foreign.id);
    let agents = vec![agent_spec("alpha"), agent_spec("beta"), foreign.clone()];
    let store = Store::open_in_memory().await.unwrap();
    agents_store::testing::register_test_agents(&store, &agents)
        .await
        .unwrap();
    for (spec, ch) in [
        (&agents[0], "ch-alpha"),
        (&agents[1], "ch-beta"),
        (&foreign, "ch-foreign"),
    ] {
        store
            .tenant(spec.tenant_id)
            .bind_channel(FakeChannel::KIND, ch, spec.key, ADMIN)
            .await
            .unwrap();
    }
    let runner = Arc::new(FakeRunner::default());
    let channel = Arc::new(FakeChannel::default());
    let clock = Arc::new(ManualClock::new(start()));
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
            min_interval: StdDuration::from_secs(600),
            catch_up_window: StdDuration::from_secs(3600),
            run_timeout: StdDuration::from_secs(5),
        },
    });
    let events = scheduler.proposal_events();
    let svc = scheduler.service(TEST_TENANT_ID);
    Env {
        store,
        runner,
        channel,
        clock,
        scheduler,
        svc,
        foreign,
        events,
    }
}

fn admin() -> Actor {
    Actor::Member(ADMIN.into())
}

fn run_for(requester: &str) -> Actor {
    Actor::Agent {
        run_id: format!("run-for-{requester}"),
        requester: requester.into(),
    }
}

fn channel(id: &str) -> ScheduleDelivery {
    ScheduleDelivery::channel(FakeChannel::KIND, id)
}

fn dm(user: &str) -> ScheduleDelivery {
    ScheduleDelivery::direct_message(FakeChannel::KIND, user)
}

fn input(cron: &str, delivery: ScheduleDelivery) -> ScheduleDraftInput {
    ScheduleDraftInput {
        cron: cron.into(),
        timezone: "Asia/Taipei".into(),
        prompt: "summarize yesterday's todos".into(),
        delivery,
    }
}

fn origin() -> ProposalOrigin {
    ProposalOrigin {
        guild_id: Some("guild-1".into()),
        channel_id: Some("ch-alpha".into()),
        thread_id: Some("thread-9".into()),
        channel_kind: None,
    }
}

fn raw_schedule(channel_key: &str) -> NewSchedule {
    NewSchedule {
        cron: "0 9 * * *".into(),
        timezone: "Asia/Taipei".into(),
        prompt: "filler".into(),
        channel_kind: FakeChannel::KIND.into(),
        channel_key: channel_key.into(),
        next_run_at: start() + Duration::days(1),
        created_by: ADMIN.into(),
    }
}

impl Env {
    fn tenant(&self) -> TenantStore {
        self.store.tenant(TEST_TENANT_ID)
    }

    fn key(&self, a: &AgentId) -> AgentKey {
        AgentKey::derive(TEST_TENANT_ID, a)
    }

    fn foreign_svc(&self) -> ScheduleService {
        self.scheduler.service(self.foreign.tenant_id)
    }

    async fn make(&self, a: &AgentId, delivery: ScheduleDelivery) -> ScheduleId {
        self.svc
            .create(a, &admin(), input("0 9 * * *", delivery))
            .await
            .expect("member create")
            .id
    }

    async fn propose_create(&self, requester: &str) -> Result<ScheduleProposal, ScheduleError> {
        self.svc
            .propose(
                &agent_a(),
                &run_for(requester),
                ScheduleChange::Create(input("0 9 * * *", channel("ch-alpha"))),
                origin(),
            )
            .await
    }

    async fn count(&self, a: &AgentId) -> usize {
        self.svc.list(a).await.unwrap().len()
    }

    fn drain(&mut self) -> Vec<ProposalEvent> {
        let mut out = Vec::new();
        while let Ok(e) = self.events.try_recv() {
            out.push(e);
        }
        out
    }

    fn sent(&self) -> Vec<OutboundTarget> {
        self.channel
            .sent
            .lock()
            .unwrap()
            .iter()
            .map(|(t, _)| t.clone())
            .collect()
    }
}

type ErrCheck = fn(&ScheduleError) -> bool;

fn is_channel_send(t: &OutboundTarget) -> bool {
    matches!(t, OutboundTarget::NewConversation { .. })
}

// ===================================================== validation (D1, D2)

#[tokio::test]
async fn member_create_validates_cron_tz_interval_and_prompt() {
    let e = env().await;
    let cases: Vec<(ScheduleDraftInput, ErrCheck)> = vec![
        (input("not a cron", channel("ch-alpha")), |e| {
            matches!(e, ScheduleError::InvalidCron { .. })
        }),
        (
            ScheduleDraftInput {
                timezone: "Mars/Olympus".into(),
                ..input("0 9 * * *", channel("ch-alpha"))
            },
            |e| matches!(e, ScheduleError::UnknownTimeZone(_)),
        ),
        (input("*/5 * * * *", channel("ch-alpha")), |e| {
            matches!(e, ScheduleError::IntervalTooShort { min_secs: 600, .. })
        }),
        (
            ScheduleDraftInput {
                prompt: "   ".into(),
                ..input("0 9 * * *", channel("ch-alpha"))
            },
            |e| matches!(e, ScheduleError::EmptyPrompt),
        ),
    ];
    for (draft, check) in cases {
        let err = e.svc.create(&agent_a(), &admin(), draft.clone()).await;
        assert!(matches!(&err, Err(x) if check(x)), "{draft:?} gave {err:?}");
        // A proposal goes through the very same validation.
        let err = e
            .svc
            .propose(
                &agent_a(),
                &run_for(ALICE),
                ScheduleChange::Create(draft.clone()),
                origin(),
            )
            .await;
        assert!(
            matches!(&err, Err(x) if check(x)),
            "proposal {draft:?} gave {err:?}"
        );
    }
    assert_eq!(e.count(&agent_a()).await, 0);
    assert!(e.svc.pending_proposals(None).await.unwrap().is_empty());
}

#[tokio::test]
async fn interval_error_message_names_the_minimum() {
    let e = env().await;
    let err = e
        .svc
        .create(
            &agent_a(),
            &admin(),
            input("*/5 * * * *", channel("ch-alpha")),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("10m"), "{err}");
}

#[tokio::test]
async fn delivery_channel_must_be_bound_to_this_agent_in_this_tenant() {
    let e = env().await;
    for ch in ["ch-beta", "ch-foreign", "ch-unknown", "", "  "] {
        let err = e
            .svc
            .create(&agent_a(), &admin(), input("0 9 * * *", channel(ch)))
            .await;
        assert!(
            matches!(err, Err(ScheduleError::ChannelNotBound)),
            "member create to {ch:?}: {err:?}"
        );
        let err = e
            .svc
            .propose(
                &agent_a(),
                &run_for(ALICE),
                ScheduleChange::Create(input("0 9 * * *", channel(ch))),
                origin(),
            )
            .await;
        assert!(
            matches!(err, Err(ScheduleError::ChannelNotBound)),
            "proposal to {ch:?}: {err:?}"
        );
    }
    // Another tenant's agent with the same slug cannot use T's channel.
    let err = e
        .foreign_svc()
        .create(
            &agent_a(),
            &admin(),
            input("0 9 * * *", channel("ch-alpha")),
        )
        .await;
    assert!(
        matches!(err, Err(ScheduleError::ChannelNotBound)),
        "{err:?}"
    );
    assert_eq!(e.count(&agent_a()).await, 0);
    assert!(e.svc.pending_proposals(None).await.unwrap().is_empty());
}

#[tokio::test]
async fn changing_a_schedule_to_an_unbound_channel_is_refused() {
    let e = env().await;
    let id = e.make(&agent_a(), channel("ch-alpha")).await;
    let err = e
        .svc
        .update(
            &agent_a(),
            &admin(),
            id,
            ScheduleChanges {
                delivery: Some(channel("ch-beta")),
                ..Default::default()
            },
        )
        .await;
    assert!(
        matches!(err, Err(ScheduleError::ChannelNotBound)),
        "{err:?}"
    );
    let err = e
        .svc
        .propose(
            &agent_a(),
            &run_for(ALICE),
            ScheduleChange::Update {
                id,
                changes: ScheduleChanges {
                    delivery: Some(channel("ch-foreign")),
                    ..Default::default()
                },
            },
            origin(),
        )
        .await;
    assert!(
        matches!(err, Err(ScheduleError::ChannelNotBound)),
        "{err:?}"
    );
    let info = e.svc.get(&agent_a(), id).await.unwrap();
    assert_eq!(info.channel_key, "ch-alpha");
}

// ================================================ DM recipient rule (D2)

#[tokio::test]
async fn member_can_only_direct_message_themselves() {
    let e = env().await;
    let err = e
        .svc
        .create(&agent_a(), &admin(), input("0 9 * * *", dm(MALLORY)))
        .await;
    assert!(
        matches!(err, Err(ScheduleError::RecipientNotAllowed)),
        "{err:?}"
    );
    let ok = e
        .svc
        .create(&agent_a(), &admin(), input("0 9 * * *", dm(ADMIN)))
        .await
        .unwrap();
    let info = e.svc.get(&agent_a(), ok.id).await.unwrap();
    assert_eq!(info.delivery, dm(ADMIN));
    assert_eq!(info.channel_key, ADMIN);

    // Redirecting an existing schedule to somebody else's DMs.
    let ch = e.make(&agent_a(), channel("ch-alpha")).await;
    let err = e
        .svc
        .update(
            &agent_a(),
            &admin(),
            ch,
            ScheduleChanges {
                delivery: Some(dm(MALLORY)),
                ..Default::default()
            },
        )
        .await;
    assert!(
        matches!(err, Err(ScheduleError::RecipientNotAllowed)),
        "{err:?}"
    );
}

#[tokio::test]
async fn slash_schedule_add_cannot_target_another_users_dm() {
    let e = env().await;
    let err = e
        .svc
        .add(
            &agent_a(),
            NewScheduleRequest {
                channel_kind: format!("{}_dm", FakeChannel::KIND),
                channel_key: MALLORY.into(),
                cron: "0 9 * * *".into(),
                timezone: "Asia/Taipei".into(),
                prompt: "x".into(),
                created_by: ADMIN.into(),
            },
        )
        .await;
    assert!(
        matches!(err, Err(ScheduleError::RecipientNotAllowed)),
        "{err:?}"
    );
}

#[tokio::test]
async fn agent_can_only_propose_direct_messages_to_its_requester() {
    let e = env().await;
    for target in [MALLORY, ADMIN, "", " ", "3003 "] {
        let err = e
            .svc
            .propose(
                &agent_a(),
                &run_for(ALICE),
                ScheduleChange::Create(input("0 9 * * *", dm(target))),
                origin(),
            )
            .await;
        assert!(
            matches!(err, Err(ScheduleError::RecipientNotAllowed)),
            "dm to {target:?}: {err:?}"
        );
    }
    assert!(e.svc.pending_proposals(None).await.unwrap().is_empty());

    let ok = e
        .svc
        .propose(
            &agent_a(),
            &run_for(ALICE),
            ScheduleChange::Create(input("0 9 * * *", dm(ALICE))),
            origin(),
        )
        .await
        .unwrap();
    let draft = ok.payload.draft.as_ref().unwrap();
    assert_eq!(draft.channel_key, ALICE);
    assert_eq!(ok.requested_by, ALICE);
}

#[tokio::test]
async fn agent_cannot_redirect_a_schedule_to_someone_elses_dm() {
    let e = env().await;
    let id = e.make(&agent_a(), channel("ch-alpha")).await;
    let err = e
        .svc
        .propose(
            &agent_a(),
            &run_for(ALICE),
            ScheduleChange::Update {
                id,
                changes: ScheduleChanges {
                    delivery: Some(dm(MALLORY)),
                    ..Default::default()
                },
            },
            origin(),
        )
        .await;
    assert!(
        matches!(err, Err(ScheduleError::RecipientNotAllowed)),
        "{err:?}"
    );
    // To the requester is fine.
    let p = e
        .svc
        .propose(
            &agent_a(),
            &run_for(ALICE),
            ScheduleChange::Update {
                id,
                changes: ScheduleChanges {
                    delivery: Some(dm(ALICE)),
                    ..Default::default()
                },
            },
            origin(),
        )
        .await
        .unwrap();
    assert_eq!(p.payload.draft.as_ref().unwrap().channel_key, ALICE);
}

#[tokio::test]
async fn a_channel_destination_spelled_as_dm_kind_cannot_bypass_the_recipient_rule() {
    // A crafted "channel" whose stored kind is the DM kind would be read
    // back as a direct message to `channel_id`.
    let e = env().await;
    let sneaky = ScheduleDelivery::Channel {
        channel_kind: format!("{}_dm", FakeChannel::KIND),
        channel_id: MALLORY.into(),
    };
    let err = e
        .svc
        .create(&agent_a(), &admin(), input("0 9 * * *", sneaky.clone()))
        .await;
    assert!(err.is_err(), "{err:?}");
    let err = e
        .svc
        .propose(
            &agent_a(),
            &run_for(ALICE),
            ScheduleChange::Create(input("0 9 * * *", sneaky)),
            origin(),
        )
        .await;
    assert!(err.is_err(), "{err:?}");
    assert_eq!(e.count(&agent_a()).await, 0);
    assert!(e.svc.pending_proposals(None).await.unwrap().is_empty());
}

#[tokio::test]
async fn approving_a_dm_proposal_delivers_to_the_requester_not_the_approver() {
    let mut e = env().await;
    let p = e
        .svc
        .propose(
            &agent_a(),
            &run_for(ALICE),
            ScheduleChange::Create(input("0 9 * * *", dm(ALICE))),
            origin(),
        )
        .await
        .unwrap();
    let out = e
        .svc
        .approve(p.id, ADMIN, DecisionSource::Discord)
        .await
        .unwrap();
    let ProposalOutcome::Approved { proposal, .. } = out else {
        panic!("{out:?}")
    };
    let sid = proposal.result_schedule.expect("created schedule");
    let info = e.svc.get(&agent_a(), sid).await.unwrap();
    assert_eq!(info.delivery, dm(ALICE));
    assert_eq!(info.created_by, ALICE);
    e.drain();
}

// ======================================================= actors (D1)

#[tokio::test]
async fn agents_cannot_change_schedules_directly() {
    let e = env().await;
    let id = e.make(&agent_a(), channel("ch-alpha")).await;
    e.svc.pause(&agent_a(), id).await.unwrap();
    let before = e.svc.get(&agent_a(), id).await.unwrap();
    let agent = run_for(ALICE);

    assert!(matches!(
        e.svc
            .create(&agent_a(), &agent, input("0 9 * * *", channel("ch-alpha")))
            .await,
        Err(ScheduleError::AgentNotAllowed)
    ));
    assert!(matches!(
        e.svc
            .update(
                &agent_a(),
                &agent,
                id,
                ScheduleChanges {
                    prompt: Some("pwned".into()),
                    ..Default::default()
                }
            )
            .await,
        Err(ScheduleError::AgentNotAllowed)
    ));
    assert!(matches!(
        e.svc.resume_by(&agent_a(), &agent, id).await,
        Err(ScheduleError::AgentNotAllowed)
    ));
    assert!(matches!(
        e.svc.delete_by(&agent_a(), &agent, id).await,
        Err(ScheduleError::AgentNotAllowed)
    ));
    assert!(matches!(
        e.svc.run_now_by(&agent_a(), &agent, id).await,
        Err(ScheduleError::AgentNotAllowed)
    ));
    e.scheduler.wait_idle().await;
    assert!(e.runner.executed.lock().unwrap().is_empty());
    let after = e.svc.get(&agent_a(), id).await.unwrap();
    assert_eq!(before, after);
    assert_eq!(e.count(&agent_a()).await, 1);
}

#[tokio::test]
async fn agents_may_pause_their_own_schedules_and_it_is_attributed() {
    let e = env().await;
    let id = e.make(&agent_a(), channel("ch-alpha")).await;
    e.svc
        .pause_by(&agent_a(), &run_for(ALICE), id)
        .await
        .unwrap();
    assert_eq!(
        e.svc.get(&agent_a(), id).await.unwrap().status,
        ScheduleStatus::Paused
    );
    let audit = e
        .tenant()
        .schedule_audit(e.key(&agent_a()), id)
        .await
        .unwrap()
        .expect("audit");
    assert_eq!(audit.changed_by.user_id, ALICE);
    assert_eq!(audit.changed_by.via_run.as_deref(), Some("run-for-2002"));
}

#[tokio::test]
async fn members_cannot_propose() {
    let e = env().await;
    let err = e
        .svc
        .propose(
            &agent_a(),
            &admin(),
            ScheduleChange::Create(input("0 9 * * *", channel("ch-alpha"))),
            origin(),
        )
        .await;
    assert!(
        matches!(err, Err(ScheduleError::MemberCannotPropose)),
        "{err:?}"
    );
}

#[tokio::test]
async fn member_update_is_attributed_and_recomputes_next_run() {
    let e = env().await;
    let id = e.make(&agent_a(), channel("ch-alpha")).await;
    // Now is 11:00 Taipei: 09:00 is tomorrow; 12:00 is today.
    let before = e.svc.get(&agent_a(), id).await.unwrap();
    assert_eq!(
        before.next_run_at.with_timezone(&Utc),
        Utc.with_ymd_and_hms(2026, 3, 3, 1, 0, 0).unwrap()
    );
    let after = e
        .svc
        .update(
            &agent_a(),
            &admin(),
            id,
            ScheduleChanges {
                cron: Some("0 12 * * *".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(after.cron, "0 12 * * *");
    assert_eq!(
        after.next_run_at.with_timezone(&Utc),
        Utc.with_ymd_and_hms(2026, 3, 2, 4, 0, 0).unwrap()
    );
    let audit = e
        .tenant()
        .schedule_audit(e.key(&agent_a()), id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(audit.changed_by.user_id, ADMIN);
    assert_eq!(audit.changed_by.via_run, None);
}

// =========================================== cross-agent / cross-tenant

#[tokio::test]
async fn another_agents_schedule_is_not_found_for_everyone() {
    let e = env().await;
    let b_id = e.make(&agent_b(), channel("ch-beta")).await;
    let before = e.svc.get(&agent_b(), b_id).await.unwrap();

    assert!(matches!(
        e.svc.get(&agent_a(), b_id).await,
        Err(ScheduleError::NotFound)
    ));
    assert!(matches!(
        e.svc.delete_by(&agent_a(), &admin(), b_id).await,
        Err(ScheduleError::NotFound)
    ));
    assert!(matches!(
        e.svc.delete(&agent_a(), b_id).await,
        Err(ScheduleError::NotFound)
    ));
    assert!(matches!(
        e.svc.pause(&agent_a(), b_id).await,
        Err(ScheduleError::NotFound)
    ));
    assert!(matches!(
        e.svc.pause_by(&agent_a(), &run_for(ALICE), b_id).await,
        Err(ScheduleError::NotFound)
    ));
    assert!(matches!(
        e.svc.resume_by(&agent_a(), &admin(), b_id).await,
        Err(ScheduleError::NotFound)
    ));
    assert!(matches!(
        e.svc.run_now_by(&agent_a(), &admin(), b_id).await,
        Err(ScheduleError::NotFound)
    ));
    assert!(matches!(
        e.svc
            .update(
                &agent_a(),
                &admin(),
                b_id,
                ScheduleChanges {
                    prompt: Some("x".into()),
                    ..Default::default()
                }
            )
            .await,
        Err(ScheduleError::NotFound)
    ));
    assert!(matches!(
        e.svc.runs(&agent_a(), b_id, 10).await,
        Err(ScheduleError::NotFound)
    ));
    for change in [
        ScheduleChange::Update {
            id: b_id,
            changes: ScheduleChanges {
                prompt: Some("x".into()),
                ..Default::default()
            },
        },
        ScheduleChange::Delete { id: b_id },
        ScheduleChange::Resume { id: b_id },
    ] {
        let err = e
            .svc
            .propose(&agent_a(), &run_for(ALICE), change.clone(), origin())
            .await;
        assert!(
            matches!(err, Err(ScheduleError::NotFound)),
            "{change:?}: {err:?}"
        );
    }
    e.scheduler.wait_idle().await;
    assert!(e.runner.executed.lock().unwrap().is_empty());
    assert!(e.svc.pending_proposals(None).await.unwrap().is_empty());
    assert_eq!(e.svc.get(&agent_b(), b_id).await.unwrap(), before);
    assert!(e.svc.list(&agent_a()).await.unwrap().is_empty());
}

#[tokio::test]
async fn another_tenants_schedules_and_proposals_are_invisible() {
    let mut e = env().await;
    let id = e.make(&agent_a(), channel("ch-alpha")).await;
    let p = e.propose_create(ALICE).await.unwrap();
    let f = e.foreign_svc();

    // Same slug in the other tenant sees nothing of T.
    assert!(f.list(&agent_a()).await.unwrap().is_empty());
    assert!(matches!(
        f.get(&agent_a(), id).await,
        Err(ScheduleError::NotFound)
    ));
    assert!(matches!(
        f.delete_by(&agent_a(), &admin(), id).await,
        Err(ScheduleError::NotFound)
    ));
    assert!(matches!(
        f.propose(
            &agent_a(),
            &run_for(ALICE),
            ScheduleChange::Delete { id },
            ProposalOrigin::default()
        )
        .await,
        Err(ScheduleError::NotFound)
    ));
    // T's agent `beta` does not exist there at all.
    assert!(matches!(
        f.list(&agent_b()).await,
        Err(ScheduleError::UnknownAgent(_))
    ));

    assert!(matches!(
        f.proposal(p.id).await,
        Err(ScheduleError::ProposalNotFound)
    ));
    assert!(matches!(
        f.approve(p.id, ADMIN, DecisionSource::Console).await,
        Err(ScheduleError::ProposalNotFound)
    ));
    assert!(matches!(
        f.reject(p.id, ADMIN, DecisionSource::Console).await,
        Err(ScheduleError::ProposalNotFound)
    ));
    assert!(matches!(
        f.set_proposal_card(p.id, "msg-1").await,
        Err(ScheduleError::ProposalNotFound)
    ));
    assert!(f.pending_proposals(None).await.unwrap().is_empty());
    assert_eq!(f.count_pending_proposals().await.unwrap(), 0);
    assert!(
        f.proposal_history(None, start() - Duration::days(30), 100)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(e.drain().is_empty(), "no decision may be broadcast");

    // Untouched in T.
    let still = e.svc.proposal(p.id).await.unwrap();
    assert_eq!(still.status, ProposalStatus::Pending);
    assert_eq!(still.card_message_id, None);
    assert_eq!(e.count(&agent_a()).await, 1);
}

#[tokio::test]
async fn proposal_listings_are_scoped_to_the_agent() {
    let e = env().await;
    let pa = e.propose_create(ALICE).await.unwrap();
    let pb = e
        .svc
        .propose(
            &agent_b(),
            &run_for(ALICE),
            ScheduleChange::Create(input("0 9 * * *", channel("ch-beta"))),
            origin(),
        )
        .await
        .unwrap();
    let a_pending: Vec<_> = e
        .svc
        .pending_proposals(Some(&agent_a()))
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.id)
        .collect();
    assert_eq!(a_pending, vec![pa.id]);
    let all: Vec<_> = e
        .svc
        .pending_proposals(None)
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.id)
        .collect();
    assert!(all.contains(&pa.id) && all.contains(&pb.id) && all.len() == 2);
    assert_eq!(e.svc.count_pending_proposals().await.unwrap(), 2);

    e.svc
        .reject(pb.id, ADMIN, DecisionSource::Console)
        .await
        .unwrap();
    let since = start() - Duration::days(30);
    assert!(
        e.svc
            .proposal_history(Some(&agent_a()), since, 50)
            .await
            .unwrap()
            .is_empty()
    );
    let hist_b = e
        .svc
        .proposal_history(Some(&agent_b()), since, 50)
        .await
        .unwrap();
    assert_eq!(hist_b.len(), 1);
    assert_eq!(hist_b[0].decided_by.as_deref(), Some(ADMIN));
    assert_eq!(e.svc.proposal_agent(&hist_b[0]), Some(agent_b()));
}

// ============================================ the limit of 10 (D3)

#[tokio::test]
async fn limit_counts_schedules_and_pending_create_proposals() {
    let mut e = env().await;
    assert_eq!(MAX_SCHEDULES_PER_AGENT, 10);
    for _ in 0..7 {
        e.make(&agent_a(), channel("ch-alpha")).await;
    }
    for _ in 0..3 {
        e.propose_create(ALICE).await.unwrap();
    }
    // 7 + 3 = 10: both the member and the agent are refused.
    let err = e
        .svc
        .create(
            &agent_a(),
            &admin(),
            input("0 9 * * *", channel("ch-alpha")),
        )
        .await;
    assert!(
        matches!(err, Err(ScheduleError::LimitReached { max: 10 })),
        "{err:?}"
    );
    assert!(err.unwrap_err().to_string().contains("10"));
    assert!(matches!(
        e.propose_create(ALICE).await,
        Err(ScheduleError::LimitReached { .. })
    ));
    // Another agent has its own budget.
    e.make(&agent_b(), channel("ch-beta")).await;

    // Proposals for existing schedules do not need a slot.
    let id = e.svc.list(&agent_a()).await.unwrap()[0].id;
    e.svc
        .propose(
            &agent_a(),
            &run_for(ALICE),
            ScheduleChange::Delete { id },
            origin(),
        )
        .await
        .unwrap();
    e.svc
        .propose(
            &agent_a(),
            &run_for(ALICE),
            ScheduleChange::Update {
                id,
                changes: ScheduleChanges {
                    cron: Some("0 8 * * *".into()),
                    ..Default::default()
                },
            },
            origin(),
        )
        .await
        .unwrap();

    // Expired proposals free their slots.
    e.clock.advance(Duration::hours(24));
    let report = e.scheduler.tick().await.unwrap();
    assert_eq!(report.proposals_expired, 5);
    e.svc
        .create(
            &agent_a(),
            &admin(),
            input("0 9 * * *", channel("ch-alpha")),
        )
        .await
        .expect("slot freed by expiry");
    e.drain();
}

#[tokio::test]
async fn rejected_proposals_free_their_slot() {
    let e = env().await;
    for _ in 0..9 {
        e.make(&agent_a(), channel("ch-alpha")).await;
    }
    let p = e.propose_create(ALICE).await.unwrap();
    assert!(matches!(
        e.svc
            .create(
                &agent_a(),
                &admin(),
                input("0 9 * * *", channel("ch-alpha"))
            )
            .await,
        Err(ScheduleError::LimitReached { .. })
    ));
    e.svc
        .reject(p.id, ADMIN, DecisionSource::Console)
        .await
        .unwrap();
    e.svc
        .create(
            &agent_a(),
            &admin(),
            input("0 9 * * *", channel("ch-alpha")),
        )
        .await
        .unwrap();
    assert_eq!(e.count(&agent_a()).await, 10);
}

#[tokio::test]
async fn approving_the_tenth_does_not_count_the_proposal_twice() {
    let e = env().await;
    for _ in 0..9 {
        e.make(&agent_a(), channel("ch-alpha")).await;
    }
    let p = e.propose_create(ALICE).await.unwrap();
    let out = e
        .svc
        .approve(p.id, ADMIN, DecisionSource::Console)
        .await
        .unwrap();
    assert!(matches!(out, ProposalOutcome::Approved { .. }), "{out:?}");
    assert_eq!(e.count(&agent_a()).await, 10);
}

#[tokio::test]
async fn concurrent_proposals_cannot_overshoot_the_limit() {
    let e = env().await;
    for _ in 0..8 {
        e.make(&agent_a(), channel("ch-alpha")).await;
    }
    let mut set = tokio::task::JoinSet::new();
    for i in 0..6 {
        let svc = e.svc.clone();
        set.spawn(async move {
            svc.propose(
                &agent_a(),
                &run_for(&format!("{}", 5000 + i)),
                ScheduleChange::Create(input("0 9 * * *", channel("ch-alpha"))),
                ProposalOrigin::default(),
            )
            .await
            .is_ok()
        });
    }
    let mut ok = 0;
    while let Some(r) = set.join_next().await {
        if r.unwrap() {
            ok += 1;
        }
    }
    assert_eq!(ok, 2);
    assert_eq!(
        e.tenant()
            .schedule_slots_used(e.key(&agent_a()), start())
            .await
            .unwrap(),
        10
    );
}

// ============================================== proposals and decisions

#[tokio::test]
async fn proposal_records_requester_run_origin_and_expiry() {
    let e = env().await;
    let p = e.propose_create(ALICE).await.unwrap();
    assert_eq!(p.status, ProposalStatus::Pending);
    assert_eq!(p.requested_by, ALICE);
    assert_eq!(p.requested_via_run, "run-for-2002");
    assert_eq!(p.origin, origin());
    assert_eq!(p.created_at, start());
    assert_eq!(p.expires_at, start() + Duration::hours(24));
    assert_eq!(p.decided_by, None);
    assert_eq!(p.decided_at, None);
    assert_eq!(p.tenant_id, TEST_TENANT_ID);
    assert_eq!(p.agent_key, e.key(&agent_a()));
    // Nothing is created until an admin approves.
    assert_eq!(e.count(&agent_a()).await, 0);

    e.svc.set_proposal_card(p.id, "card-77").await.unwrap();
    assert_eq!(
        e.svc
            .proposal(p.id)
            .await
            .unwrap()
            .card_message_id
            .as_deref(),
        Some("card-77")
    );
}

#[tokio::test]
async fn approve_creates_schedule_once_and_broadcasts_once() {
    let mut e = env().await;
    let p = e.propose_create(ALICE).await.unwrap();
    e.clock.advance(Duration::hours(3));
    let out = e
        .svc
        .approve(p.id, ADMIN, DecisionSource::Discord)
        .await
        .unwrap();
    let ProposalOutcome::Approved {
        proposal,
        next_run_at,
    } = out
    else {
        panic!("{out:?}")
    };
    assert_eq!(proposal.status, ProposalStatus::Approved);
    assert_eq!(proposal.decided_by.as_deref(), Some(ADMIN));
    assert_eq!(proposal.decided_at, Some(start() + Duration::hours(3)));
    let next = next_run_at.expect("next run reported");
    let sid = proposal.result_schedule.unwrap();
    let info = e.svc.get(&agent_a(), sid).await.unwrap();
    assert_eq!(info.next_run_at, next);
    assert_eq!(info.status, ScheduleStatus::Active);

    let events = e.drain();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].source, DecisionSource::Discord);
    assert_eq!(events[0].tenant_id, TEST_TENANT_ID);
    assert_eq!(events[0].agent, agent_a());
    assert_eq!(events[0].next_run_at, Some(next));
    assert_eq!(
        events[0].proposal.origin.thread_id.as_deref(),
        Some("thread-9")
    );

    // Double click / second admin: no second schedule, no second event,
    // and a later reject cannot flip it.
    for out in [
        e.svc
            .approve(p.id, "9999", DecisionSource::Console)
            .await
            .unwrap(),
        e.svc
            .reject(p.id, "9999", DecisionSource::Console)
            .await
            .unwrap(),
    ] {
        assert!(matches!(out, ProposalOutcome::AlreadyClosed(_)), "{out:?}");
    }
    assert_eq!(e.count(&agent_a()).await, 1);
    assert!(e.drain().is_empty());
    let p = e.svc.proposal(p.id).await.unwrap();
    assert_eq!(p.status, ProposalStatus::Approved);
    assert_eq!(p.decided_by.as_deref(), Some(ADMIN));
}

#[tokio::test]
async fn concurrent_approvals_apply_once() {
    let e = env().await;
    let p = e.propose_create(ALICE).await.unwrap();
    let mut set = tokio::task::JoinSet::new();
    for i in 0..5 {
        let svc = e.svc.clone();
        set.spawn(async move {
            svc.approve(p.id, &format!("{}", 100 + i), DecisionSource::Console)
                .await
                .unwrap()
        });
    }
    let mut approved = 0;
    while let Some(r) = set.join_next().await {
        if matches!(r.unwrap(), ProposalOutcome::Approved { .. }) {
            approved += 1;
        }
    }
    assert_eq!(approved, 1);
    assert_eq!(e.count(&agent_a()).await, 1);
}

#[tokio::test]
async fn reject_changes_nothing_and_cannot_be_approved_later() {
    let mut e = env().await;
    let id = e.make(&agent_a(), channel("ch-alpha")).await;
    let before = e.svc.get(&agent_a(), id).await.unwrap();
    let p = e
        .svc
        .propose(
            &agent_a(),
            &run_for(ALICE),
            ScheduleChange::Delete { id },
            origin(),
        )
        .await
        .unwrap();
    let out = e
        .svc
        .reject(p.id, ADMIN, DecisionSource::Console)
        .await
        .unwrap();
    let ProposalOutcome::Rejected(rejected) = out else {
        panic!("{out:?}")
    };
    assert_eq!(rejected.status, ProposalStatus::Rejected);
    assert_eq!(rejected.decided_by.as_deref(), Some(ADMIN));
    let ev = e.drain();
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].source, DecisionSource::Console);
    assert_eq!(ev[0].proposal.status, ProposalStatus::Rejected);

    let again = e
        .svc
        .approve(p.id, ADMIN, DecisionSource::Discord)
        .await
        .unwrap();
    assert!(matches!(again, ProposalOutcome::AlreadyClosed(_)));
    assert_eq!(e.svc.get(&agent_a(), id).await.unwrap(), before);
}

#[tokio::test]
async fn proposals_expire_exactly_after_24_hours_via_the_tick() {
    let mut e = env().await;
    let p = e.propose_create(ALICE).await.unwrap();
    e.clock.advance(Duration::hours(24) - Duration::seconds(1));
    assert_eq!(e.scheduler.tick().await.unwrap().proposals_expired, 0);
    assert_eq!(
        e.svc.proposal(p.id).await.unwrap().status,
        ProposalStatus::Pending
    );
    assert!(e.drain().is_empty());

    e.clock.advance(Duration::seconds(1));
    assert_eq!(e.scheduler.tick().await.unwrap().proposals_expired, 1);
    let expired = e.svc.proposal(p.id).await.unwrap();
    assert_eq!(expired.status, ProposalStatus::Expired);
    assert_eq!(expired.decided_by, None);
    let ev = e.drain();
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0].source, DecisionSource::Expiry);
    assert_eq!(ev[0].proposal.id, p.id);
    assert_eq!(ev[0].proposal.origin.thread_id.as_deref(), Some("thread-9"));

    // A second sweep does not report it again; it can no longer be approved.
    assert_eq!(e.scheduler.tick().await.unwrap().proposals_expired, 0);
    let out = e
        .svc
        .approve(p.id, ADMIN, DecisionSource::Discord)
        .await
        .unwrap();
    assert!(matches!(out, ProposalOutcome::AlreadyClosed(_)), "{out:?}");
    assert_eq!(e.count(&agent_a()).await, 0);
    assert!(e.drain().is_empty());
    // It shows up in the history.
    let hist = e
        .svc
        .proposal_history(Some(&agent_a()), start() - Duration::days(1), 10)
        .await
        .unwrap();
    assert_eq!(hist.len(), 1);
    assert_eq!(hist[0].status, ProposalStatus::Expired);
}

#[tokio::test]
async fn approve_or_reject_past_expiry_before_the_sweep_expires_it() {
    let mut e = env().await;
    let p1 = e.propose_create(ALICE).await.unwrap();
    let p2 = e.propose_create(ALICE).await.unwrap();
    e.clock.advance(Duration::hours(25));
    let out = e
        .svc
        .approve(p1.id, ADMIN, DecisionSource::Discord)
        .await
        .unwrap();
    assert!(matches!(out, ProposalOutcome::Expired(_)), "{out:?}");
    let out = e
        .svc
        .reject(p2.id, ADMIN, DecisionSource::Discord)
        .await
        .unwrap();
    assert!(
        matches!(
            &out,
            ProposalOutcome::Expired(_) | ProposalOutcome::AlreadyClosed(_)
        ),
        "{out:?}"
    );
    for id in [p1.id, p2.id] {
        let p = e.svc.proposal(id).await.unwrap();
        assert_eq!(p.status, ProposalStatus::Expired, "{p:?}");
        assert_eq!(p.decided_by, None);
    }
    assert_eq!(e.count(&agent_a()).await, 0);
    // Each expiry is broadcast exactly once, as an expiry.
    let ev = e.drain();
    let mut ids: Vec<_> = ev.iter().map(|x| x.proposal.id).collect();
    ids.sort_by_key(|i| i.0);
    ids.dedup();
    assert_eq!(ids.len(), ev.len(), "duplicate events: {ev:?}");
    assert_eq!(ev.len(), 2, "{ev:?}");
    assert!(ev.iter().all(|x| x.source == DecisionSource::Expiry));
    assert_eq!(e.scheduler.tick().await.unwrap().proposals_expired, 0);
}

#[tokio::test]
async fn approval_fails_with_reason_when_target_is_gone() {
    let mut e = env().await;
    let id = e.make(&agent_a(), channel("ch-alpha")).await;
    e.svc.pause(&agent_a(), id).await.unwrap();
    let mut proposals = Vec::new();
    for change in [
        ScheduleChange::Update {
            id,
            changes: ScheduleChanges {
                cron: Some("0 8 * * *".into()),
                ..Default::default()
            },
        },
        ScheduleChange::Delete { id },
        ScheduleChange::Resume { id },
    ] {
        proposals.push(
            e.svc
                .propose(&agent_a(), &run_for(ALICE), change, origin())
                .await
                .unwrap(),
        );
    }
    e.svc.delete_by(&agent_a(), &admin(), id).await.unwrap();
    e.drain();
    for p in proposals {
        let out = e
            .svc
            .approve(p.id, ADMIN, DecisionSource::Console)
            .await
            .unwrap();
        let ProposalOutcome::Failed(f) = out else {
            panic!("{:?}: {out:?}", p.kind)
        };
        assert_eq!(f.status, ProposalStatus::Failed);
        assert_eq!(
            f.failure,
            Some(ProposalFailure::TargetMissing),
            "{:?}",
            p.kind
        );
        assert_eq!(f.decided_by.as_deref(), Some(ADMIN));
        let ev = e.drain();
        assert_eq!(ev.len(), 1, "{:?}", p.kind);
        assert_eq!(ev[0].proposal.status, ProposalStatus::Failed);
    }
    assert_eq!(e.count(&agent_a()).await, 0);
}

#[tokio::test]
async fn approval_fails_when_limit_was_reached_meanwhile() {
    let e = env().await;
    let p = e.propose_create(ALICE).await.unwrap();
    // Somebody filled the agent up behind the service's back.
    for _ in 0..10 {
        e.tenant()
            .create_schedule(e.key(&agent_a()), raw_schedule("ch-alpha"))
            .await
            .unwrap();
    }
    let out = e
        .svc
        .approve(p.id, ADMIN, DecisionSource::Console)
        .await
        .unwrap();
    let ProposalOutcome::Failed(f) = out else {
        panic!("{out:?}")
    };
    assert_eq!(f.failure, Some(ProposalFailure::LimitReached));
    assert_eq!(e.count(&agent_a()).await, 10);
}

#[tokio::test]
async fn approval_fails_when_delivery_channel_was_unbound() {
    let e = env().await;
    let p = e.propose_create(ALICE).await.unwrap();
    e.tenant()
        .unbind_channel(FakeChannel::KIND, "ch-alpha")
        .await
        .unwrap();
    let out = e
        .svc
        .approve(p.id, ADMIN, DecisionSource::Console)
        .await
        .unwrap();
    let ProposalOutcome::Failed(f) = out else {
        panic!("{out:?}")
    };
    assert_eq!(f.failure, Some(ProposalFailure::ChannelNotBound));
    assert_eq!(e.count(&agent_a()).await, 0);
}

#[tokio::test]
async fn channel_rebound_to_another_agent_fails_approval() {
    let e = env().await;
    let p = e.propose_create(ALICE).await.unwrap();
    e.tenant()
        .bind_channel(FakeChannel::KIND, "ch-alpha", e.key(&agent_b()), ADMIN)
        .await
        .unwrap();
    let out = e
        .svc
        .approve(p.id, ADMIN, DecisionSource::Console)
        .await
        .unwrap();
    assert!(
        matches!(&out, ProposalOutcome::Failed(f) if f.failure == Some(ProposalFailure::ChannelNotBound)),
        "{out:?}"
    );
    assert_eq!(e.count(&agent_a()).await, 0);
}

#[tokio::test]
async fn update_proposal_carries_before_and_after_and_applies_on_approval() {
    let e = env().await;
    let id = e.make(&agent_a(), channel("ch-alpha")).await;
    let p = e
        .svc
        .propose(
            &agent_a(),
            &run_for(ALICE),
            ScheduleChange::Update {
                id,
                changes: ScheduleChanges {
                    cron: Some("0 8 * * *".into()),
                    ..Default::default()
                },
            },
            origin(),
        )
        .await
        .unwrap();
    assert_eq!(p.target, Some(id));
    let before = p.payload.before.as_ref().expect("before snapshot");
    let after = p.payload.draft.as_ref().expect("full draft");
    assert_eq!(before.settings.cron, "0 9 * * *");
    assert_eq!(after.cron, "0 8 * * *");
    // The draft is the full schedule, not just the changed field.
    assert_eq!(after.prompt, before.settings.prompt);
    assert_eq!(after.channel_key, "ch-alpha");
    // Not applied before approval.
    assert_eq!(e.svc.get(&agent_a(), id).await.unwrap().cron, "0 9 * * *");

    let out = e
        .svc
        .approve(p.id, ADMIN, DecisionSource::Console)
        .await
        .unwrap();
    assert!(matches!(out, ProposalOutcome::Approved { .. }), "{out:?}");
    let info = e.svc.get(&agent_a(), id).await.unwrap();
    assert_eq!(info.cron, "0 8 * * *");
    // 11:00 Taipei now: next 08:00 Taipei is tomorrow 00:00 UTC.
    assert_eq!(
        info.next_run_at.with_timezone(&Utc),
        Utc.with_ymd_and_hms(2026, 3, 3, 0, 0, 0).unwrap()
    );
    let audit = e
        .tenant()
        .schedule_audit(e.key(&agent_a()), id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(audit.changed_by.user_id, ALICE);
    assert!(audit.changed_by.via_run.is_some());
}

#[tokio::test]
async fn noop_and_nonsense_proposals_are_refused() {
    let e = env().await;
    let id = e.make(&agent_a(), channel("ch-alpha")).await;
    assert!(matches!(
        e.svc
            .propose(
                &agent_a(),
                &run_for(ALICE),
                ScheduleChange::Update {
                    id,
                    changes: ScheduleChanges::default()
                },
                origin()
            )
            .await,
        Err(ScheduleError::NothingToChange)
    ));
    assert!(matches!(
        e.svc
            .propose(
                &agent_a(),
                &run_for(ALICE),
                ScheduleChange::Resume { id },
                origin()
            )
            .await,
        Err(ScheduleError::NotPaused)
    ));
    assert!(matches!(
        e.svc
            .propose(
                &agent_a(),
                &run_for(ALICE),
                ScheduleChange::Delete {
                    id: ScheduleId(uuid::Uuid::new_v4())
                },
                origin()
            )
            .await,
        Err(ScheduleError::NotFound)
    ));
    assert!(e.svc.pending_proposals(None).await.unwrap().is_empty());
    assert!(matches!(
        ScheduleService::parse_proposal_id("../../etc"),
        Err(ScheduleError::ProposalNotFound)
    ));
}

#[tokio::test]
async fn resume_and_delete_proposals_take_effect_only_when_approved() {
    let e = env().await;
    let id = e.make(&agent_a(), channel("ch-alpha")).await;
    e.svc.pause(&agent_a(), id).await.unwrap();
    let resume = e
        .svc
        .propose(
            &agent_a(),
            &run_for(ALICE),
            ScheduleChange::Resume { id },
            origin(),
        )
        .await
        .unwrap();
    assert_eq!(
        e.svc.get(&agent_a(), id).await.unwrap().status,
        ScheduleStatus::Paused
    );
    e.svc
        .approve(resume.id, ADMIN, DecisionSource::Console)
        .await
        .unwrap();
    assert_eq!(
        e.svc.get(&agent_a(), id).await.unwrap().status,
        ScheduleStatus::Active
    );
    let delete = e
        .svc
        .propose(
            &agent_a(),
            &run_for(ALICE),
            ScheduleChange::Delete { id },
            origin(),
        )
        .await
        .unwrap();
    assert_eq!(e.count(&agent_a()).await, 1);
    e.svc
        .approve(delete.id, ADMIN, DecisionSource::Console)
        .await
        .unwrap();
    assert_eq!(e.count(&agent_a()).await, 0);
}

// ====================================================== delivery (D2)

#[tokio::test]
async fn due_dm_schedule_is_sent_to_the_recipient_only() {
    let e = env().await;
    let id = e.make(&agent_a(), dm(ADMIN)).await;
    let next = e.svc.get(&agent_a(), id).await.unwrap().next_run_at;
    e.clock.set(next.with_timezone(&Utc));
    let report = e.scheduler.tick().await.unwrap();
    assert_eq!(report.started, 1);
    e.scheduler.wait_idle().await;

    let sent = e.sent();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(
        sent[0],
        OutboundTarget::DirectMessage {
            channel_kind: FakeChannel::KIND.into(),
            user_id: ADMIN.into()
        }
    );
    let msg = e.channel.sent.lock().unwrap()[0].1.text.clone();
    assert!(
        msg.contains(&id.to_string()) || msg.contains("schedule"),
        "{msg}"
    );
    // Replies to DMs are not processed, so the DM is not a run conversation.
    assert!(e.runner.delivered.lock().unwrap().is_empty());
    let info = e.svc.get(&agent_a(), id).await.unwrap();
    assert_eq!(
        info.last_run.as_ref().and_then(|r| r.delivery.clone()),
        Some(DeliveryStatus::Delivered)
    );
    assert!(info.next_run_at > next, "next run advanced");
}

#[tokio::test]
async fn failed_dm_is_recorded_and_never_falls_back_to_a_channel() {
    let e = env().await;
    let id = e.make(&agent_a(), dm(ADMIN)).await;
    let closed = "Cannot send messages to this user (50007)";
    e.channel.fail_direct_messages(Some(closed));

    // Manual run and a due run both fail the same way.
    e.svc.run_now_by(&agent_a(), &admin(), id).await.unwrap();
    e.scheduler.wait_idle().await;
    let next = e.svc.get(&agent_a(), id).await.unwrap().next_run_at;
    e.clock.set(next.with_timezone(&Utc));
    e.scheduler.tick().await.unwrap();
    e.scheduler.wait_idle().await;

    assert_eq!(e.runner.executed.lock().unwrap().len(), 2);
    assert!(
        e.sent().iter().all(|t| !is_channel_send(t)),
        "fell back to a channel: {:?}",
        e.sent()
    );
    assert!(e.sent().is_empty());

    let list = e.svc.list(&agent_a()).await.unwrap();
    let info = list.iter().find(|s| s.id == id).unwrap();
    assert_eq!(
        info.status,
        ScheduleStatus::Active,
        "schedule stays enabled"
    );
    assert!(info.next_run_at > next);
    match info.last_run.as_ref().and_then(|r| r.delivery.clone()) {
        Some(DeliveryStatus::Failed { error }) => {
            assert!(error.contains("50007"), "{error}")
        }
        other => panic!("delivery failure not recorded: {other:?}"),
    }
    let runs = e.svc.runs(&agent_a(), id, 10).await.unwrap();
    assert_eq!(runs.len(), 2);
    assert!(
        runs.iter()
            .all(|r| matches!(r.delivery, Some(DeliveryStatus::Failed { .. })))
    );

    // Once the user opens their DMs again, delivery succeeds again.
    e.channel.fail_direct_messages(None);
    e.svc.run_now_by(&agent_a(), &admin(), id).await.unwrap();
    e.scheduler.wait_idle().await;
    let info = e.svc.get(&agent_a(), id).await.unwrap();
    assert_eq!(
        info.last_run.and_then(|r| r.delivery),
        Some(DeliveryStatus::Delivered)
    );
}

#[tokio::test]
async fn a_dm_failure_of_one_schedule_does_not_affect_channel_schedules() {
    let e = env().await;
    let dm_id = e.make(&agent_a(), dm(ADMIN)).await;
    let ch_id = e.make(&agent_a(), channel("ch-alpha")).await;
    e.channel.fail_direct_messages(Some("closed"));
    let next = e.svc.get(&agent_a(), dm_id).await.unwrap().next_run_at;
    e.clock.set(next.with_timezone(&Utc));
    assert_eq!(e.scheduler.tick().await.unwrap().started, 2);
    e.scheduler.wait_idle().await;

    let sent = e.sent();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(matches!(
        &sent[0],
        OutboundTarget::NewConversation { channel_key, .. } if channel_key == "ch-alpha"
    ));
    let ch = e.svc.get(&agent_a(), ch_id).await.unwrap();
    assert_eq!(
        ch.last_run.and_then(|r| r.delivery),
        Some(DeliveryStatus::Delivered)
    );
    let d = e.svc.get(&agent_a(), dm_id).await.unwrap();
    assert!(matches!(
        d.last_run.and_then(|r| r.delivery),
        Some(DeliveryStatus::Failed { .. })
    ));
}
