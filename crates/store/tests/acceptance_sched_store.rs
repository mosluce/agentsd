//! Acceptance (agent-schedules, track "core", task 1.1): the store side of
//! schedule proposals, the schedule tools flag and delivery status. Black
//! box: a `TenantStore` of tenant A, handed ids and keys of tenant B (or of
//! another agent), must neither see nor change them.

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentKey};
use agents_store::{
    AgentDefinition, CheckFailure, Decision, DeliveryStatus, NewProposal, NewSchedule,
    ProposalApply, ProposalFailure, ProposalKind, ProposalOrigin, ProposalPayload, ProposalStatus,
    RunStatus, ScheduleChecks, ScheduleDraft, ScheduleProposal, Store, TenantStore,
};
use chrono::{DateTime, Duration, TimeZone, Utc};

fn def(slug: &str) -> AgentDefinition {
    AgentDefinition {
        slug: AgentId::new(slug).unwrap(),
        name: format!("Agent {slug}"),
        model: "claude-test".into(),
        effort: Effort::default(),
        network: NetworkMode::default(),
        instructions: String::new(),
        connectors: vec![],
        resources: None,
        disabled: false,
    }
}

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 5, 1, 0, 0, 0).unwrap()
}

fn draft(channel: &str) -> ScheduleDraft {
    ScheduleDraft {
        cron: "0 9 * * *".into(),
        timezone: "UTC".into(),
        prompt: "p".into(),
        channel_kind: "discord".into(),
        channel_key: channel.into(),
    }
}

fn new_schedule(channel: &str) -> NewSchedule {
    NewSchedule {
        cron: "0 9 * * *".into(),
        timezone: "UTC".into(),
        prompt: "p".into(),
        channel_kind: "discord".into(),
        channel_key: channel.into(),
        next_run_at: t0() + Duration::hours(9),
        created_by: "admin".into(),
    }
}

fn create_proposal(at: DateTime<Utc>) -> NewProposal {
    NewProposal {
        kind: ProposalKind::Create,
        target: None,
        payload: ProposalPayload {
            draft: Some(draft("chan-a")),
            before: None,
        },
        requested_by: "alice".into(),
        requested_via_run: "run-1".into(),
        origin: ProposalOrigin {
            guild_id: Some("g".into()),
            channel_id: Some("chan-a".into()),
            thread_id: Some("th".into()),
            channel_kind: None,
        },
        created_at: at,
        expires_at: at + Duration::hours(24),
    }
}

fn limit(max: u32) -> ScheduleChecks {
    ScheduleChecks {
        max_schedules: Some(max),
        bound_channel: None,
    }
}

struct World {
    a: TenantStore,
    b: TenantStore,
    /// Tenant A: `assistant` (bound to chan-a) and `helper`.
    a_key: AgentKey,
    a_helper: AgentKey,
    /// Tenant B: `assistant` (bound to chan-b).
    b_key: AgentKey,
}

async fn world() -> World {
    let store = Store::open_in_memory().await.unwrap();
    let op = store.operator();
    let ta = op.create_tenant("A", "owner-a").await.unwrap();
    let tb = op.create_tenant("B", "owner-b").await.unwrap();
    let a = store.tenant(ta.id);
    let b = store.tenant(tb.id);
    let a_key = a.create_agent(def("assistant")).await.unwrap().key;
    let a_helper = a.create_agent(def("helper")).await.unwrap().key;
    let b_key = b.create_agent(def("assistant")).await.unwrap().key;
    a.bind_channel("discord", "chan-a", a_key, "admin")
        .await
        .unwrap();
    b.bind_channel("discord", "chan-b", b_key, "admin")
        .await
        .unwrap();
    World {
        a,
        b,
        a_key,
        a_helper,
        b_key,
    }
}

async fn pending(ts: &TenantStore, key: AgentKey) -> ScheduleProposal {
    ts.create_proposal(key, create_proposal(t0()), &limit(10))
        .await
        .unwrap()
        .unwrap()
}

// ------------------------------------------------- schedule tools flag

#[tokio::test]
async fn schedule_tools_are_on_by_default_and_scoped_per_tenant_agent() {
    let w = world().await;
    assert_eq!(
        w.a.schedule_tools_enabled(w.a_key).await.unwrap(),
        Some(true)
    );
    assert_eq!(
        w.b.schedule_tools_enabled(w.b_key).await.unwrap(),
        Some(true)
    );

    assert!(
        w.a.set_schedule_tools_enabled(w.a_key, false)
            .await
            .unwrap()
    );
    assert_eq!(
        w.a.schedule_tools_enabled(w.a_key).await.unwrap(),
        Some(false)
    );
    // Other agents untouched.
    assert_eq!(
        w.a.schedule_tools_enabled(w.a_helper).await.unwrap(),
        Some(true)
    );
    assert_eq!(
        w.b.schedule_tools_enabled(w.b_key).await.unwrap(),
        Some(true)
    );

    // Tenant B cannot read or flip A's agent.
    assert_eq!(w.b.schedule_tools_enabled(w.a_key).await.unwrap(), None);
    assert!(!w.b.set_schedule_tools_enabled(w.a_key, true).await.unwrap());
    assert_eq!(
        w.a.schedule_tools_enabled(w.a_key).await.unwrap(),
        Some(false)
    );
}

// ------------------------------------------------- proposals: isolation

#[tokio::test]
async fn another_tenant_cannot_see_or_decide_a_proposal() {
    let w = world().await;
    let p = pending(&w.a, w.a_key).await;

    assert_eq!(w.b.proposal(p.id).await.unwrap(), None);
    assert!(w.b.pending_proposals(None).await.unwrap().is_empty());
    assert!(
        w.b.pending_proposals(Some(w.a_key))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(w.b.count_pending_proposals().await.unwrap(), 0);
    assert!(
        w.b.proposal_history(None, t0() - Duration::days(1), 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(!w.b.set_proposal_card(p.id, "m").await.unwrap());
    assert_eq!(w.b.reject_proposal(p.id, "evil", t0()).await.unwrap(), None);
    assert_eq!(
        w.b.fail_proposal(p.id, "evil", ProposalFailure::Invalid, t0())
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        w.b.apply_proposal(
            p.id,
            ProposalApply::Create(new_schedule("chan-a")),
            &ScheduleChecks::default(),
            "evil",
            t0()
        )
        .await
        .unwrap(),
        None
    );
    // Sweeping with A's key from B does nothing to A.
    assert!(
        w.b.expire_proposals(w.a_key, t0() + Duration::days(2))
            .await
            .unwrap()
            .is_empty()
    );
    // B cannot create proposals for A's agent.
    assert!(
        w.b.create_proposal(w.a_key, create_proposal(t0()), &limit(10))
            .await
            .is_err()
    );

    let still = w.a.proposal(p.id).await.unwrap().unwrap();
    assert_eq!(still, p);
    assert!(w.a.list_schedules(w.a_key).await.unwrap().is_empty());
    assert!(w.b.list_schedules(w.b_key).await.unwrap().is_empty());
}

#[tokio::test]
async fn proposal_for_another_tenants_schedule_is_refused() {
    let w = world().await;
    let b_sched =
        w.b.create_schedule(w.b_key, new_schedule("chan-b"))
            .await
            .unwrap();
    let mut np = create_proposal(t0());
    np.kind = ProposalKind::Delete;
    np.target = Some(b_sched.id);
    np.payload = ProposalPayload::default();
    let out =
        w.a.create_proposal(w.a_key, np.clone(), &ScheduleChecks::default())
            .await
            .unwrap();
    assert_eq!(out, Err(CheckFailure::TargetMissing));
    // Nor for another agent of the same tenant.
    let helper_sched =
        w.a.create_schedule(w.a_helper, new_schedule("chan-a"))
            .await
            .unwrap();
    np.target = Some(helper_sched.id);
    let out =
        w.a.create_proposal(w.a_key, np, &ScheduleChecks::default())
            .await
            .unwrap();
    assert_eq!(out, Err(CheckFailure::TargetMissing));
    assert!(w.a.pending_proposals(None).await.unwrap().is_empty());
}

#[tokio::test]
async fn bound_channel_check_is_per_tenant_and_agent() {
    let w = world().await;
    let checks = |ch: &str| ScheduleChecks {
        max_schedules: Some(10),
        bound_channel: Some(("discord".into(), ch.into())),
    };
    // chan-b is B's; chan-a is bound to `assistant`, not `helper`.
    for (key, ch) in [(w.a_key, "chan-b"), (w.a_helper, "chan-a")] {
        let out =
            w.a.create_proposal(key, create_proposal(t0()), &checks(ch))
                .await
                .unwrap();
        assert_eq!(out, Err(CheckFailure::ChannelNotBound), "{ch}");
        let out =
            w.a.create_schedule_checked(key, new_schedule(ch), &checks(ch), t0())
                .await
                .unwrap();
        assert_eq!(out.map(|_| ()), Err(CheckFailure::ChannelNotBound), "{ch}");
    }
    assert!(
        w.a.create_proposal(w.a_key, create_proposal(t0()), &checks("chan-a"))
            .await
            .unwrap()
            .is_ok()
    );
}

#[tokio::test]
async fn pending_listing_and_history_are_per_agent() {
    let w = world().await;
    let pa = pending(&w.a, w.a_key).await;
    let ph = pending(&w.a, w.a_helper).await;
    let only_a = w.a.pending_proposals(Some(w.a_key)).await.unwrap();
    assert_eq!(only_a.iter().map(|p| p.id).collect::<Vec<_>>(), vec![pa.id]);
    assert_eq!(w.a.count_pending_proposals().await.unwrap(), 2);

    w.a.reject_proposal(ph.id, "admin", t0() + Duration::hours(1))
        .await
        .unwrap();
    let since = t0() - Duration::days(30);
    assert!(
        w.a.proposal_history(Some(w.a_key), since, 10)
            .await
            .unwrap()
            .is_empty()
    );
    let h =
        w.a.proposal_history(Some(w.a_helper), since, 10)
            .await
            .unwrap();
    assert_eq!(h.len(), 1);
    assert_eq!(h[0].status, ProposalStatus::Rejected);
    assert_eq!(h[0].decided_by.as_deref(), Some("admin"));
    assert_eq!(h[0].decided_at, Some(t0() + Duration::hours(1)));
    // History respects `since`.
    assert!(
        w.a.proposal_history(None, t0() + Duration::minutes(1), 10)
            .await
            .unwrap()
            .is_empty()
    );
}

// --------------------------------------------- proposals: limit, expiry

#[tokio::test]
async fn pending_create_proposals_count_until_they_expire() {
    let w = world().await;
    for _ in 0..8 {
        w.a.create_schedule(w.a_key, new_schedule("chan-a"))
            .await
            .unwrap();
    }
    pending(&w.a, w.a_key).await;
    pending(&w.a, w.a_key).await;
    assert_eq!(w.a.schedule_slots_used(w.a_key, t0()).await.unwrap(), 10);
    let out =
        w.a.create_proposal(w.a_key, create_proposal(t0()), &limit(10))
            .await
            .unwrap();
    assert_eq!(out.map(|_| ()), Err(CheckFailure::LimitReached));
    let out =
        w.a.create_schedule_checked(w.a_key, new_schedule("chan-a"), &limit(10), t0())
            .await
            .unwrap();
    assert_eq!(out.map(|_| ()), Err(CheckFailure::LimitReached));
    // Another agent's budget is separate.
    assert_eq!(w.a.schedule_slots_used(w.a_helper, t0()).await.unwrap(), 0);

    // Past expiry they no longer count, even before the sweep.
    let later = t0() + Duration::hours(24);
    assert_eq!(w.a.schedule_slots_used(w.a_key, later).await.unwrap(), 8);
    let expired = w.a.expire_proposals(w.a_key, later).await.unwrap();
    assert_eq!(expired.len(), 2);
    assert!(expired.iter().all(|p| p.status == ProposalStatus::Expired));
    assert!(expired.iter().all(|p| p.decided_by.is_none()));
    // Idempotent.
    assert!(
        w.a.expire_proposals(w.a_key, later)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn expired_proposal_cannot_be_applied_or_rejected() {
    let w = world().await;
    let p = pending(&w.a, w.a_key).await;
    let late = t0() + Duration::hours(24);
    let d =
        w.a.apply_proposal(
            p.id,
            ProposalApply::Create(new_schedule("chan-a")),
            &limit(10),
            "admin",
            late,
        )
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(d, Decision::Expired(_)), "{d:?}");
    let d =
        w.a.reject_proposal(p.id, "admin", late)
            .await
            .unwrap()
            .unwrap();
    assert!(matches!(d, Decision::AlreadyDecided(_)), "{d:?}");
    assert_eq!(
        w.a.proposal(p.id).await.unwrap().unwrap().status,
        ProposalStatus::Expired
    );
    assert!(w.a.list_schedules(w.a_key).await.unwrap().is_empty());
}

#[tokio::test]
async fn apply_with_mismatched_kind_is_refused_and_changes_nothing() {
    let w = world().await;
    let p = pending(&w.a, w.a_key).await;
    assert!(
        w.a.apply_proposal(p.id, ProposalApply::Delete, &limit(10), "admin", t0())
            .await
            .is_err()
    );
    assert_eq!(
        w.a.proposal(p.id).await.unwrap().unwrap().status,
        ProposalStatus::Pending
    );
}

#[tokio::test]
async fn approved_create_records_result_and_requester_as_creator() {
    let w = world().await;
    let p = pending(&w.a, w.a_key).await;
    let mut new = new_schedule("chan-a");
    new.created_by = "alice".into();
    let d =
        w.a.apply_proposal(p.id, ProposalApply::Create(new), &limit(10), "admin", t0())
            .await
            .unwrap()
            .unwrap();
    let Decision::Decided(done) = d else {
        panic!("{d:?}")
    };
    assert_eq!(done.status, ProposalStatus::Approved);
    let sid = done.result_schedule.expect("result schedule");
    let s = w.a.schedule(w.a_key, sid).await.unwrap().unwrap();
    assert_eq!(s.created_by, "alice");
    assert_eq!(w.b.schedule(w.b_key, sid).await.unwrap(), None);
}

#[tokio::test]
async fn deleting_an_agent_removes_its_proposals_only() {
    let w = world().await;
    let gone = pending(&w.a, w.a_helper).await;
    let kept = pending(&w.a, w.a_key).await;
    assert!(w.a.delete_agent(w.a_helper).await.unwrap());
    assert_eq!(w.a.proposal(gone.id).await.unwrap(), None);
    assert!(w.a.proposal(kept.id).await.unwrap().is_some());
}

// ------------------------------------------------------ delivery status

#[tokio::test]
async fn delivery_status_is_recorded_per_run_and_scoped() {
    let w = world().await;
    let s =
        w.a.create_schedule(w.a_key, new_schedule("chan-a"))
            .await
            .unwrap();
    let run = w.a.start_run(w.a_key, s.id).await.unwrap().unwrap();
    w.a.finish_run(w.a_key, run, RunStatus::Failed, "delivery failed")
        .await
        .unwrap();
    let failed = DeliveryStatus::Failed {
        error: "closed DMs (50007)".into(),
    };
    // Neither another tenant nor another agent can write it.
    assert!(!w.b.record_delivery(w.a_key, run, &failed).await.unwrap());
    assert!(!w.a.record_delivery(w.a_helper, run, &failed).await.unwrap());
    assert_eq!(
        w.a.list_runs(w.a_key, s.id, 1).await.unwrap()[0].delivery,
        None
    );
    assert!(w.a.record_delivery(w.a_key, run, &failed).await.unwrap());
    let latest = w.a.latest_runs(w.a_key).await.unwrap();
    assert_eq!(latest.len(), 1);
    assert_eq!(latest[0].delivery, Some(failed));
    assert!(w.b.latest_runs(w.a_key).await.unwrap().is_empty());
    assert!(w.a.latest_runs(w.a_helper).await.unwrap().is_empty());
}
