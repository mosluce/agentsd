use chrono::{Duration, TimeZone};

use super::*;
use crate::{AgentStore, ChangedBy, DeliveryStatus, Store};

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap()
}

fn draft(kind: &str, key: &str) -> ScheduleDraft {
    ScheduleDraft {
        cron: "0 9 * * *".into(),
        timezone: "Asia/Taipei".into(),
        prompt: "news".into(),
        channel_kind: kind.into(),
        channel_key: key.into(),
    }
}

fn new_schedule() -> NewSchedule {
    NewSchedule {
        cron: "0 9 * * *".into(),
        timezone: "UTC".into(),
        prompt: "p".into(),
        channel_kind: "discord".into(),
        channel_key: "c1".into(),
        next_run_at: t0() + Duration::hours(9),
        created_by: "admin".into(),
    }
}

fn proposal(kind: ProposalKind, target: Option<ScheduleId>) -> NewProposal {
    NewProposal {
        kind,
        target,
        payload: ProposalPayload {
            draft: Some(draft("discord_dm", "u1")),
            before: None,
        },
        requested_by: "u1".into(),
        requested_via_run: "run-1".into(),
        origin: ProposalOrigin {
            guild_id: Some("g".into()),
            channel_id: Some("c1".into()),
            thread_id: Some("t1".into()),
            channel_kind: None,
        },
        created_at: t0(),
        expires_at: t0() + Duration::hours(24),
    }
}

fn limit(max: u32) -> ScheduleChecks {
    ScheduleChecks {
        max_schedules: Some(max),
        bound_channel: None,
    }
}

async fn second_agent(store: &Store, agent: &AgentStore, slug: &str) -> AgentKey {
    store
        .tenant(agent.tenant_id())
        .create_agent(crate::test_util::definition(slug))
        .await
        .unwrap()
        .key
}

#[tokio::test]
async fn proposals_are_invisible_across_tenants_and_agents() {
    let (store, agent) = crate::test_util::agent("a").await;
    let ts_a = store.tenant(agent.tenant_id());
    let b = second_agent(&store, &agent, "b").await;
    let p = ts_a
        .create_proposal(
            agent.key(),
            proposal(ProposalKind::Create, None),
            &limit(10),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(p.status, ProposalStatus::Pending);
    assert_eq!(p.payload.draft, Some(draft("discord_dm", "u1")));
    assert_eq!(ts_a.proposal(p.id).await.unwrap(), Some(p.clone()));

    // Other agent of the same tenant: not listed.
    assert!(ts_a.pending_proposals(Some(b)).await.unwrap().is_empty());
    assert_eq!(ts_a.pending_proposals(None).await.unwrap(), vec![p.clone()]);
    assert_eq!(
        ts_a.pending_proposals(Some(agent.key())).await.unwrap(),
        vec![p.clone()]
    );

    // Other tenant: not found, cannot be decided or annotated.
    let other = store.operator().create_tenant("t2", "o2").await.unwrap();
    let ts_b = store.tenant(other.id);
    assert_eq!(ts_b.proposal(p.id).await.unwrap(), None);
    assert!(ts_b.pending_proposals(None).await.unwrap().is_empty());
    assert_eq!(ts_b.count_pending_proposals().await.unwrap(), 0);
    assert_eq!(ts_b.reject_proposal(p.id, "x", t0()).await.unwrap(), None);
    assert_eq!(
        ts_b.apply_proposal(
            p.id,
            ProposalApply::Create(new_schedule()),
            &ScheduleChecks::default(),
            "x",
            t0()
        )
        .await
        .unwrap(),
        None
    );
    assert!(!ts_b.set_proposal_card(p.id, "m").await.unwrap());
    assert!(
        ts_b.expire_proposals(agent.key(), t0() + Duration::days(2))
            .await
            .unwrap()
            .is_empty()
    );
    // A proposal for another tenant's agent cannot be created.
    assert!(matches!(
        ts_b.create_proposal(
            agent.key(),
            proposal(ProposalKind::Create, None),
            &limit(10)
        )
        .await,
        Err(StoreError::NotFound(_))
    ));
    assert_eq!(
        ts_a.proposal(p.id).await.unwrap().unwrap().status,
        ProposalStatus::Pending
    );
    assert_eq!(ts_a.count_pending_proposals().await.unwrap(), 1);
}

#[tokio::test]
async fn target_of_another_agent_is_missing() {
    let (store, agent) = crate::test_util::agent("a").await;
    let ts = store.tenant(agent.tenant_id());
    let b = second_agent(&store, &agent, "b").await;
    let theirs = ts.create_schedule(b, new_schedule()).await.unwrap();
    assert_eq!(
        ts.create_proposal(
            agent.key(),
            proposal(ProposalKind::Delete, Some(theirs.id)),
            &limit(10)
        )
        .await
        .unwrap(),
        Err(CheckFailure::TargetMissing)
    );
    assert!(matches!(
        ts.create_proposal(
            agent.key(),
            proposal(ProposalKind::Delete, None),
            &limit(10)
        )
        .await,
        Err(StoreError::InvalidArgument(_))
    ));
}

#[tokio::test]
async fn pending_create_proposals_count_towards_the_limit() {
    let (store, agent) = crate::test_util::agent("a").await;
    let ts = store.tenant(agent.tenant_id());
    let a = agent.key();
    ts.create_schedule(a, new_schedule()).await.unwrap();
    let first = ts
        .create_proposal(a, proposal(ProposalKind::Create, None), &limit(2))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ts.schedule_slots_used(a, t0()).await.unwrap(), 2);
    assert_eq!(
        ts.create_proposal(a, proposal(ProposalKind::Create, None), &limit(2))
            .await
            .unwrap(),
        Err(CheckFailure::LimitReached)
    );
    // Direct creation is refused by the limit too, until the pending
    // proposal expires.
    assert_eq!(
        ts.create_schedule_checked(a, new_schedule(), &limit(2), t0())
            .await
            .unwrap(),
        Err(CheckFailure::LimitReached)
    );
    ts.reject_proposal(first.id, "admin", t0()).await.unwrap();
    let live = ts
        .create_proposal(a, proposal(ProposalKind::Create, None), &limit(2))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        ts.create_schedule_checked(a, new_schedule(), &limit(2), t0())
            .await
            .unwrap(),
        Err(CheckFailure::LimitReached)
    );
    // Approving the pending proposal itself still fits.
    let d = ts
        .apply_proposal(
            live.id,
            ProposalApply::Create(new_schedule()),
            &limit(2),
            "admin",
            t0() + Duration::hours(1),
        )
        .await
        .unwrap()
        .unwrap();
    let Decision::Decided(p) = d else {
        panic!("{d:?}")
    };
    assert_eq!(p.status, ProposalStatus::Approved);
    assert_eq!(p.decided_by.as_deref(), Some("admin"));
    let created = p.result_schedule.unwrap();
    let s = ts.schedule(a, created).await.unwrap().unwrap();
    assert_eq!(s.prompt, "p");
    assert_eq!(ts.list_schedules(a).await.unwrap().len(), 2);
    // Expired pending proposals no longer take a slot.
    ts.delete_schedule(a, created).await.unwrap();
    ts.create_proposal(a, proposal(ProposalKind::Create, None), &limit(2))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ts.schedule_slots_used(a, t0()).await.unwrap(), 2);
    assert_eq!(
        ts.schedule_slots_used(a, t0() + Duration::hours(24))
            .await
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn approval_fails_when_limit_reached_meanwhile() {
    let (store, agent) = crate::test_util::agent("a").await;
    let ts = store.tenant(agent.tenant_id());
    let a = agent.key();
    let p = ts
        .create_proposal(a, proposal(ProposalKind::Create, None), &limit(1))
        .await
        .unwrap()
        .unwrap();
    // An admin fills the last slot directly (unchecked write).
    ts.create_schedule(a, new_schedule()).await.unwrap();
    let d = ts
        .apply_proposal(
            p.id,
            ProposalApply::Create(new_schedule()),
            &limit(1),
            "admin",
            t0(),
        )
        .await
        .unwrap()
        .unwrap();
    let Decision::Decided(p) = d else {
        panic!("{d:?}")
    };
    assert_eq!(p.status, ProposalStatus::Failed);
    assert_eq!(p.failure, Some(ProposalFailure::LimitReached));
    assert_eq!(ts.list_schedules(a).await.unwrap().len(), 1);
}

#[tokio::test]
async fn update_delete_resume_apply_and_fail_on_missing_target() {
    let (store, agent) = crate::test_util::agent("a").await;
    let ts = store.tenant(agent.tenant_id());
    let a = agent.key();
    let s = ts.create_schedule(a, new_schedule()).await.unwrap();
    let checks = ScheduleChecks::default();

    let up = ts
        .create_proposal(a, proposal(ProposalKind::Update, Some(s.id)), &checks)
        .await
        .unwrap()
        .unwrap();
    let next = t0() + Duration::hours(8);
    let update = ScheduleUpdate {
        cron: "0 8 * * *".into(),
        timezone: "UTC".into(),
        prompt: "new".into(),
        channel_kind: "discord_dm".into(),
        channel_key: "u1".into(),
        next_run_at: next,
    };
    let d = ts
        .apply_proposal(up.id, ProposalApply::Update(update), &checks, "admin", t0())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(d.proposal().status, ProposalStatus::Approved);
    let after = ts.schedule(a, s.id).await.unwrap().unwrap();
    assert_eq!(after.cron, "0 8 * * *");
    assert_eq!(after.next_run_at, next);
    assert_eq!(after.channel_kind, "discord_dm");
    let audit = ts.schedule_audit(a, s.id).await.unwrap().unwrap();
    assert_eq!(
        audit.changed_by,
        ChangedBy {
            user_id: "u1".into(),
            via_run: Some("run-1".into())
        }
    );

    ts.set_schedule_paused(a, s.id, true).await.unwrap();
    let resume = ts
        .create_proposal(a, proposal(ProposalKind::Resume, Some(s.id)), &checks)
        .await
        .unwrap()
        .unwrap();
    let later = t0() + Duration::days(1);
    ts.apply_proposal(
        resume.id,
        ProposalApply::Resume { next_run_at: later },
        &checks,
        "admin",
        t0(),
    )
    .await
    .unwrap()
    .unwrap();
    let after = ts.schedule(a, s.id).await.unwrap().unwrap();
    assert!(!after.paused);
    assert_eq!(after.next_run_at, later);

    let del = ts
        .create_proposal(a, proposal(ProposalKind::Delete, Some(s.id)), &checks)
        .await
        .unwrap()
        .unwrap();
    let del2 = ts
        .create_proposal(a, proposal(ProposalKind::Delete, Some(s.id)), &checks)
        .await
        .unwrap()
        .unwrap();
    // Applying with the wrong action is a caller bug.
    assert!(matches!(
        ts.apply_proposal(
            del.id,
            ProposalApply::Resume { next_run_at: later },
            &checks,
            "admin",
            t0()
        )
        .await,
        Err(StoreError::InvalidArgument(_))
    ));
    let d = ts
        .apply_proposal(del.id, ProposalApply::Delete, &checks, "admin", t0())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(d.proposal().status, ProposalStatus::Approved);
    assert_eq!(ts.schedule(a, s.id).await.unwrap(), None);

    // The second delete's target is gone: failed with the reason.
    let d = ts
        .apply_proposal(del2.id, ProposalApply::Delete, &checks, "admin", t0())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(d.proposal().status, ProposalStatus::Failed);
    assert_eq!(d.proposal().failure, Some(ProposalFailure::TargetMissing));
    assert_eq!(d.proposal().decided_by.as_deref(), Some("admin"));
    assert!(d.proposal().decided_at.is_some());
}

#[tokio::test]
async fn delivery_channel_must_be_bound_to_the_agent() {
    let (store, agent) = crate::test_util::agent("a").await;
    let ts = store.tenant(agent.tenant_id());
    let a = agent.key();
    let b = second_agent(&store, &agent, "b").await;
    ts.bind_channel("discord", "ca", a, "admin").await.unwrap();
    ts.bind_channel("discord", "cb", b, "admin").await.unwrap();
    let checks = |key: &str| ScheduleChecks {
        max_schedules: Some(10),
        bound_channel: Some(("discord".into(), key.into())),
    };
    assert!(
        ts.create_schedule_checked(a, new_schedule(), &checks("ca"), t0())
            .await
            .unwrap()
            .is_ok()
    );
    for key in ["cb", "unbound"] {
        assert_eq!(
            ts.create_schedule_checked(a, new_schedule(), &checks(key), t0())
                .await
                .unwrap(),
            Err(CheckFailure::ChannelNotBound),
            "{key}"
        );
    }
    // The channel was unbound between proposal and approval.
    let p = ts
        .create_proposal(a, proposal(ProposalKind::Create, None), &checks("ca"))
        .await
        .unwrap()
        .unwrap();
    ts.unbind_channel("discord", "ca").await.unwrap();
    let d = ts
        .apply_proposal(
            p.id,
            ProposalApply::Create(new_schedule()),
            &checks("ca"),
            "admin",
            t0(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(d.proposal().failure, Some(ProposalFailure::ChannelNotBound));
    assert_eq!(ts.list_schedules(a).await.unwrap().len(), 1);
    // Another tenant binding the same channel id does not count.
    let other = store.operator().create_tenant("t2", "o2").await.unwrap();
    let ots = store.tenant(other.id);
    let oa = ots
        .create_agent(crate::test_util::definition("a"))
        .await
        .unwrap()
        .key;
    ots.bind_channel("discord", "ca", oa, "x").await.unwrap();
    assert_eq!(
        ts.create_schedule_checked(a, new_schedule(), &checks("ca"), t0())
            .await
            .unwrap(),
        Err(CheckFailure::ChannelNotBound)
    );
}

#[tokio::test]
async fn reject_expire_and_final_states() {
    let (store, agent) = crate::test_util::agent("a").await;
    let ts = store.tenant(agent.tenant_id());
    let a = agent.key();
    let checks = limit(10);
    let p1 = ts
        .create_proposal(a, proposal(ProposalKind::Create, None), &checks)
        .await
        .unwrap()
        .unwrap();
    let mut late = proposal(ProposalKind::Create, None);
    late.created_at = t0() + Duration::hours(2);
    late.expires_at = t0() + Duration::hours(26);
    let p2 = ts.create_proposal(a, late, &checks).await.unwrap().unwrap();
    assert!(ts.set_proposal_card(p1.id, "msg-1").await.unwrap());

    let d = ts
        .reject_proposal(p1.id, "admin", t0())
        .await
        .unwrap()
        .unwrap();
    let Decision::Decided(r) = &d else {
        panic!("{d:?}")
    };
    assert_eq!(r.status, ProposalStatus::Rejected);
    assert_eq!(r.card_message_id.as_deref(), Some("msg-1"));
    // Deciding again reports the final state.
    let again = ts
        .apply_proposal(
            p1.id,
            ProposalApply::Create(new_schedule()),
            &checks,
            "admin2",
            t0(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        &again,
        Decision::AlreadyDecided(p)
            if p.status == ProposalStatus::Rejected && p.decided_by.as_deref() == Some("admin")
    ));
    assert!(ts.list_schedules(a).await.unwrap().is_empty());

    // Sweep at +24h: p2 (expires at +26h) stays pending.
    assert!(
        ts.expire_proposals(a, t0() + Duration::hours(24))
            .await
            .unwrap()
            .is_empty()
    );
    let expired = ts
        .expire_proposals(a, t0() + Duration::hours(26))
        .await
        .unwrap();
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].id, p2.id);
    assert_eq!(expired[0].status, ProposalStatus::Expired);
    assert_eq!(expired[0].decided_by, None);
    let d = ts
        .apply_proposal(
            p2.id,
            ProposalApply::Create(new_schedule()),
            &checks,
            "admin",
            t0() + Duration::hours(30),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(d, Decision::AlreadyDecided(_)));
    assert!(ts.list_schedules(a).await.unwrap().is_empty());

    // History lists both, newest first; nothing pending.
    let history = ts.proposal_history(Some(a), t0(), 30).await.unwrap();
    assert_eq!(
        history.iter().map(|p| p.id).collect::<Vec<_>>(),
        [p2.id, p1.id]
    );
    assert!(ts.pending_proposals(Some(a)).await.unwrap().is_empty());
    assert!(
        ts.proposal_history(Some(a), t0() + Duration::hours(3), 30)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn deciding_after_expiry_without_sweep_expires() {
    let (store, agent) = crate::test_util::agent("a").await;
    let ts = store.tenant(agent.tenant_id());
    let p = ts
        .create_proposal(
            agent.key(),
            proposal(ProposalKind::Create, None),
            &limit(10),
        )
        .await
        .unwrap()
        .unwrap();
    let d = ts
        .apply_proposal(
            p.id,
            ProposalApply::Create(new_schedule()),
            &limit(10),
            "admin",
            t0() + Duration::hours(24),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(&d, Decision::Expired(p) if p.status == ProposalStatus::Expired));
    assert!(ts.list_schedules(agent.key()).await.unwrap().is_empty());
    let f = ts
        .fail_proposal(p.id, "admin", ProposalFailure::Invalid, t0())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(f, Decision::AlreadyDecided(_)));
}

#[tokio::test]
async fn deleting_the_agent_deletes_its_proposals() {
    let (store, agent) = crate::test_util::agent("a").await;
    let ts = store.tenant(agent.tenant_id());
    let p = ts
        .create_proposal(
            agent.key(),
            proposal(ProposalKind::Create, None),
            &limit(10),
        )
        .await
        .unwrap()
        .unwrap();
    ts.delete_agent(agent.key()).await.unwrap();
    assert_eq!(ts.proposal(p.id).await.unwrap(), None);
}

#[tokio::test]
async fn schedule_tools_flag_defaults_on_and_is_tenant_scoped() {
    let (store, agent) = crate::test_util::agent("a").await;
    let ts = store.tenant(agent.tenant_id());
    assert_eq!(
        ts.schedule_tools_enabled(agent.key()).await.unwrap(),
        Some(true)
    );
    assert!(
        ts.set_schedule_tools_enabled(agent.key(), false)
            .await
            .unwrap()
    );
    assert_eq!(
        ts.schedule_tools_enabled(agent.key()).await.unwrap(),
        Some(false)
    );
    let other = store.operator().create_tenant("t2", "o2").await.unwrap();
    let ots = store.tenant(other.id);
    assert_eq!(ots.schedule_tools_enabled(agent.key()).await.unwrap(), None);
    assert!(
        !ots.set_schedule_tools_enabled(agent.key(), true)
            .await
            .unwrap()
    );
    assert_eq!(
        ts.schedule_tools_enabled(agent.key()).await.unwrap(),
        Some(false)
    );
}

#[tokio::test]
async fn progress_display_defaults_to_delete_and_is_tenant_scoped() {
    use agents_core::ProgressDisplay;
    let (store, agent) = crate::test_util::agent("a").await;
    let ts = store.tenant(agent.tenant_id());
    assert_eq!(
        ts.progress_display(agent.key()).await.unwrap(),
        Some(ProgressDisplay::Delete)
    );
    for v in ProgressDisplay::ALL {
        assert!(ts.set_progress_display(agent.key(), v).await.unwrap());
        assert_eq!(ts.progress_display(agent.key()).await.unwrap(), Some(v));
    }
    ts.set_progress_display(agent.key(), ProgressDisplay::Keep)
        .await
        .unwrap();
    let other = store.operator().create_tenant("t2", "o2").await.unwrap();
    let ots = store.tenant(other.id);
    assert_eq!(ots.progress_display(agent.key()).await.unwrap(), None);
    assert!(
        !ots.set_progress_display(agent.key(), ProgressDisplay::Off)
            .await
            .unwrap()
    );
    assert_eq!(
        ts.progress_display(agent.key()).await.unwrap(),
        Some(ProgressDisplay::Keep)
    );
}

#[tokio::test]
async fn progress_display_rejects_invalid_raw_values() {
    let (store, agent) = crate::test_util::agent("a").await;
    let res = sqlx::query("UPDATE agents SET progress_display = 'bogus' WHERE agent_key = ?")
        .bind(agent.key().to_string())
        .execute(store.pool())
        .await;
    assert!(res.is_err());
}

#[tokio::test]
async fn delivery_status_is_recorded_per_run() {
    let (store, agent) = crate::test_util::agent("a").await;
    let ts = store.tenant(agent.tenant_id());
    let a = agent.key();
    let s = ts.create_schedule(a, new_schedule()).await.unwrap();
    let r1 = ts.start_run(a, s.id).await.unwrap().unwrap();
    ts.finish_run(a, r1, crate::RunStatus::Succeeded, "")
        .await
        .unwrap();
    assert!(
        ts.record_delivery(a, r1, &DeliveryStatus::Delivered)
            .await
            .unwrap()
    );
    let r2 = ts.start_run(a, s.id).await.unwrap().unwrap();
    let failed = DeliveryStatus::Failed {
        error: "closed DMs".into(),
    };
    assert!(ts.record_delivery(a, r2, &failed).await.unwrap());
    let runs = ts.list_runs(a, s.id, 10).await.unwrap();
    assert_eq!(
        runs.iter().find(|r| r.id == r1).unwrap().delivery,
        Some(DeliveryStatus::Delivered)
    );
    assert_eq!(
        runs.iter().find(|r| r.id == r2).unwrap().delivery,
        Some(failed.clone())
    );
    let latest = ts.latest_runs(a).await.unwrap();
    assert_eq!(latest.len(), 1);
    assert_eq!(latest[0].schedule_id, s.id);

    // Another agent or tenant cannot touch the run.
    let b = second_agent(&store, &agent, "b").await;
    assert!(!ts.record_delivery(b, r1, &failed).await.unwrap());
    assert!(ts.latest_runs(b).await.unwrap().is_empty());
    let other = store.operator().create_tenant("t2", "o2").await.unwrap();
    assert!(
        !store
            .tenant(other.id)
            .record_delivery(a, r1, &failed)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn paused_by_and_resume_record_the_actor() {
    let (store, agent) = crate::test_util::agent("a").await;
    let ts = store.tenant(agent.tenant_id());
    let a = agent.key();
    let s = ts.create_schedule(a, new_schedule()).await.unwrap();
    assert_eq!(ts.schedule_audit(a, s.id).await.unwrap(), None);
    let by = ChangedBy {
        user_id: "u9".into(),
        via_run: Some("run-9".into()),
    };
    assert!(ts.set_schedule_paused_by(a, s.id, true, &by).await.unwrap());
    assert!(ts.schedule(a, s.id).await.unwrap().unwrap().paused);
    assert_eq!(
        ts.schedule_audit(a, s.id)
            .await
            .unwrap()
            .unwrap()
            .changed_by,
        by
    );
    let member = ChangedBy {
        user_id: "admin".into(),
        via_run: None,
    };
    let next = t0() + Duration::days(3);
    assert!(ts.resume_schedule(a, s.id, next, &member).await.unwrap());
    let after = ts.schedule(a, s.id).await.unwrap().unwrap();
    assert!(!after.paused);
    assert_eq!(after.next_run_at, next);
    assert_eq!(
        ts.schedule_audit(a, s.id)
            .await
            .unwrap()
            .unwrap()
            .changed_by,
        member
    );
    let b = second_agent(&store, &agent, "b").await;
    assert!(!ts.set_schedule_paused_by(b, s.id, true, &by).await.unwrap());
}

#[tokio::test]
async fn origin_channel_kind_round_trips() {
    let (store, agent) = crate::test_util::agent("a").await;
    let ts = store.tenant(agent.tenant_id());
    let mut with_kind = proposal(ProposalKind::Create, None);
    with_kind.origin.channel_kind = Some("console".into());
    let p = ts
        .create_proposal(agent.key(), with_kind, &limit(10))
        .await
        .unwrap()
        .unwrap();
    let read = ts.proposal(p.id).await.unwrap().unwrap();
    assert_eq!(read.origin.channel_kind.as_deref(), Some("console"));
    // Proposals made before the kind was recorded read back as `None`.
    let legacy = ts
        .create_proposal(
            agent.key(),
            proposal(ProposalKind::Create, None),
            &limit(10),
        )
        .await
        .unwrap()
        .unwrap();
    let legacy = ts.proposal(legacy.id).await.unwrap().unwrap();
    assert_eq!(legacy.origin.channel_kind, None);
}
