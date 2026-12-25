//! Blind acceptance for the LINE store layer (line-shared-oa).

use agents_core::{AgentKey, TenantId, TenantRole};
use agents_store::{
    GroupRedeem, LINE_CODE_TTL, LineCodeKind, LinePushReason, LinePushSummary, LineTargetKind,
    NewLinePush, Store,
};
use chrono::{DateTime, Duration, Utc};

const MAX: u32 = 100;
const PER: u32 = 20;
const UNKNOWN: &str = "2222-2222";

fn t0() -> DateTime<Utc> {
    "2026-11-08T10:00:00Z".parse().unwrap()
}

async fn tenant(s: &Store, name: &str, owner: &str) -> TenantId {
    s.operator().create_tenant(name, owner).await.unwrap().id
}

async fn gcode(s: &Store, t: TenantId, by: &str, now: DateTime<Utc>) -> String {
    s.tenant(t)
        .create_line_code(LineCodeKind::Group, by, now)
        .await
        .unwrap()
        .code
}

/// A person signed in with LINE user `line_user` who owns tenant `t`.
async fn line_owner(s: &Store, t: TenantId, line_user: &str) {
    let p = s
        .accounts()
        .sign_in(
            &agents_store::IdentityProfile {
                kind: agents_store::IdentityKind::Line,
                ext_id: line_user.into(),
                display_name: "Name".into(),
                username: String::new(),
            },
            t0(),
        )
        .await
        .unwrap()
        .person;
    s.tenant(t)
        .add_member(p.as_str(), TenantRole::Owner)
        .await
        .unwrap();
}

async fn redeem_g(
    s: &Store,
    code: &str,
    g: &str,
    max: u32,
    per: u32,
    now: DateTime<Utc>,
) -> GroupRedeem {
    s.operator()
        .redeem_group_code(code, g, "Group", max, per, now)
        .await
        .unwrap()
}

#[tokio::test]
async fn group_code_single_use_and_claim_listed() {
    let s = Store::open_in_memory().await.unwrap();
    let a = tenant(&s, "a", "ua").await;
    let c = s
        .tenant(a)
        .create_line_code(LineCodeKind::Group, "ua", t0())
        .await
        .unwrap();
    assert_eq!(c.expires_at, t0() + LINE_CODE_TTL);
    assert_eq!(c.code.len(), 9);
    assert_eq!(c.code.as_bytes()[4], b'-');
    // Lowercase / unseparated input is accepted.
    let raw = c.code.replace('-', "").to_lowercase();
    assert_eq!(
        redeem_g(&s, &raw, "g1", MAX, PER, t0()).await,
        GroupRedeem::Claimed { tenant: a }
    );
    assert_eq!(
        redeem_g(&s, &c.code, "g2", MAX, PER, t0()).await,
        GroupRedeem::Invalid
    );
    let claims = s.tenant(a).line_group_claims().await.unwrap();
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].group_id, "g1");
    assert_eq!(claims[0].group_name, "Group");
    assert_eq!(claims[0].claimed_by, "ua");
    assert!(s.tenant(a).line_group_claim("g1").await.unwrap().is_some());
    assert!(s.tenant(a).line_group_claim("g2").await.unwrap().is_none());
    let (t, cl) = s.operator().line_group_owner("g1").await.unwrap().unwrap();
    assert_eq!(t, a);
    assert_eq!(cl.group_id, "g1");
    assert_eq!(s.operator().line_group_count().await.unwrap(), 1);
}

#[tokio::test]
async fn code_expiry_ten_minutes() {
    let s = Store::open_in_memory().await.unwrap();
    let a = tenant(&s, "a", "ua").await;
    let c = gcode(&s, a, "ua", t0()).await;
    let late = t0() + Duration::minutes(10) + Duration::seconds(1);
    assert_eq!(
        redeem_g(&s, &c, "g1", MAX, PER, late).await,
        GroupRedeem::Invalid
    );
    let c = gcode(&s, a, "ua", t0()).await;
    assert_eq!(
        redeem_g(&s, &c, "g1", MAX, PER, t0() + Duration::minutes(9)).await,
        GroupRedeem::Claimed { tenant: a }
    );
}

#[tokio::test]
async fn new_code_replaces_earlier_unused_code_of_same_kind_and_user() {
    let s = Store::open_in_memory().await.unwrap();
    let a = tenant(&s, "a", "ua").await;
    let c1 = gcode(&s, a, "ua", t0()).await;
    let c2 = gcode(&s, a, "ua", t0()).await;
    assert_ne!(c1, c2);
    assert_eq!(
        redeem_g(&s, &c1, "g1", MAX, PER, t0()).await,
        GroupRedeem::Invalid
    );
    assert_eq!(
        redeem_g(&s, &c2, "g1", MAX, PER, t0()).await,
        GroupRedeem::Claimed { tenant: a }
    );
}

#[tokio::test]
async fn already_owned_consumes_code() {
    let s = Store::open_in_memory().await.unwrap();
    let a = tenant(&s, "a", "ua").await;
    let c = gcode(&s, a, "ua", t0()).await;
    redeem_g(&s, &c, "g1", MAX, PER, t0()).await;
    let c2 = gcode(&s, a, "ua", t0()).await;
    assert_eq!(
        redeem_g(&s, &c2, "g1", MAX, PER, t0()).await,
        GroupRedeem::AlreadyOwned { tenant: a }
    );
    assert_eq!(
        redeem_g(&s, &c2, "g1", MAX, PER, t0()).await,
        GroupRedeem::Invalid
    );
    assert_eq!(s.tenant(a).line_group_claims().await.unwrap().len(), 1);
}

#[tokio::test]
async fn taken_by_other_keeps_code_usable_and_claim_unchanged() {
    let s = Store::open_in_memory().await.unwrap();
    let a = tenant(&s, "a", "ua").await;
    let b = tenant(&s, "b", "ub").await;
    let ca = gcode(&s, a, "ua", t0()).await;
    redeem_g(&s, &ca, "g1", MAX, PER, t0()).await;
    let cb = gcode(&s, b, "ub", t0()).await;
    let out = redeem_g(&s, &cb, "g1", MAX, PER, t0()).await;
    assert_eq!(out, GroupRedeem::TakenByOther);
    let dbg = format!("{out:?}");
    assert!(!dbg.contains(&a.to_string()) && !dbg.contains(&b.to_string()));
    assert_eq!(
        s.operator()
            .line_group_owner("g1")
            .await
            .unwrap()
            .unwrap()
            .0,
        a
    );
    assert!(s.tenant(b).line_group_claims().await.unwrap().is_empty());
    // Still usable in another group.
    assert_eq!(
        redeem_g(&s, &cb, "g2", MAX, PER, t0()).await,
        GroupRedeem::Claimed { tenant: b }
    );
}

#[tokio::test]
async fn limits_per_tenant_and_platform_keep_code() {
    let s = Store::open_in_memory().await.unwrap();
    let a = tenant(&s, "a", "ua").await;
    let b = tenant(&s, "b", "ub").await;
    let c = gcode(&s, a, "ua", t0()).await;
    assert_eq!(
        redeem_g(&s, &c, "g1", MAX, 2, t0()).await,
        GroupRedeem::Claimed { tenant: a }
    );
    let c = gcode(&s, a, "ua", t0()).await;
    assert_eq!(
        redeem_g(&s, &c, "g2", MAX, 2, t0()).await,
        GroupRedeem::Claimed { tenant: a }
    );
    let c = gcode(&s, a, "ua", t0()).await;
    assert_eq!(
        redeem_g(&s, &c, "g3", MAX, 2, t0()).await,
        GroupRedeem::TenantLimit { tenant: a }
    );
    // Code still usable once the limit allows it.
    assert_eq!(
        redeem_g(&s, &c, "g3", MAX, 3, t0()).await,
        GroupRedeem::Claimed { tenant: a }
    );
    // Platform limit: 3 claimed, max_total 3.
    let cb = gcode(&s, b, "ub", t0()).await;
    assert_eq!(
        redeem_g(&s, &cb, "g4", 3, PER, t0()).await,
        GroupRedeem::Capacity
    );
    assert_eq!(
        redeem_g(&s, &cb, "g4", 4, PER, t0()).await,
        GroupRedeem::Claimed { tenant: b }
    );
    assert_eq!(s.operator().line_group_count().await.unwrap(), 4);
}

#[tokio::test]
async fn group_lockout_after_five_failures() {
    let s = Store::open_in_memory().await.unwrap();
    let a = tenant(&s, "a", "ua").await;
    for _ in 0..4 {
        assert_eq!(
            redeem_g(&s, UNKNOWN, "g1", MAX, PER, t0()).await,
            GroupRedeem::Invalid
        );
    }
    assert!(
        !s.operator()
            .line_code_locked("group:g1", t0())
            .await
            .unwrap()
    );
    assert_eq!(
        redeem_g(&s, UNKNOWN, "g1", MAX, PER, t0()).await,
        GroupRedeem::Invalid
    );
    assert!(
        s.operator()
            .line_code_locked("group:g1", t0())
            .await
            .unwrap()
    );
    assert_eq!(
        redeem_g(&s, UNKNOWN, "g1", MAX, PER, t0()).await,
        GroupRedeem::Locked
    );
    let m1 = t0() + Duration::minutes(1);
    let m2 = t0() + Duration::minutes(2);
    let c = gcode(&s, a, "ua", m1).await;
    // Valid code refused while locked, and not consumed.
    assert_eq!(
        redeem_g(&s, &c, "g1", MAX, PER, m2).await,
        GroupRedeem::Locked
    );
    // A different group is unaffected (and consumes the still-valid code).
    assert_eq!(
        redeem_g(&s, &c, "g2", MAX, PER, m2).await,
        GroupRedeem::Claimed { tenant: a }
    );
    assert!(
        s.operator()
            .line_code_locked("group:g1", t0() + Duration::minutes(14))
            .await
            .unwrap()
    );
    assert!(
        !s.operator()
            .line_code_locked("group:g1", t0() + Duration::minutes(16))
            .await
            .unwrap()
    );
    let c3 = gcode(&s, a, "ua", t0() + Duration::minutes(15)).await;
    assert_eq!(
        redeem_g(&s, &c3, "g1", MAX, PER, t0() + Duration::minutes(16)).await,
        GroupRedeem::Claimed { tenant: a }
    );
}

#[tokio::test]
async fn lockout_resets_on_success() {
    let s = Store::open_in_memory().await.unwrap();
    let a = tenant(&s, "a", "ua").await;
    for _ in 0..4 {
        redeem_g(&s, UNKNOWN, "g1", MAX, PER, t0()).await;
    }
    let c = gcode(&s, a, "ua", t0()).await;
    assert_eq!(
        redeem_g(&s, &c, "g1", MAX, PER, t0()).await,
        GroupRedeem::Claimed { tenant: a }
    );
    // Counter cleared: four more failures do not lock.
    for _ in 0..4 {
        assert_eq!(
            redeem_g(&s, UNKNOWN, "g1", MAX, PER, t0()).await,
            GroupRedeem::Invalid
        );
    }
    assert!(
        !s.operator()
            .line_code_locked("group:g1", t0())
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn suspended_tenant_codes_invalid_until_resumed() {
    let s = Store::open_in_memory().await.unwrap();
    let a = tenant(&s, "a", "ua").await;
    let g = gcode(&s, a, "ua", t0()).await;
    assert!(s.operator().suspend(a).await.unwrap());
    assert_eq!(
        redeem_g(&s, &g, "g1", MAX, PER, t0()).await,
        GroupRedeem::Invalid
    );
    assert!(s.operator().resume(a).await.unwrap());
    assert_eq!(
        redeem_g(&s, &g, "g1", MAX, PER, t0()).await,
        GroupRedeem::Claimed { tenant: a }
    );
}

#[tokio::test]
async fn suspended_tenant_keeps_claims_and_line_identities() {
    let s = Store::open_in_memory().await.unwrap();
    let a = tenant(&s, "a", "ua").await;
    let g = gcode(&s, a, "ua", t0()).await;
    redeem_g(&s, &g, "g1", MAX, PER, t0()).await;
    line_owner(&s, a, "u1").await;
    s.operator().suspend(a).await.unwrap();
    assert_eq!(
        s.operator()
            .line_group_owner("g1")
            .await
            .unwrap()
            .unwrap()
            .0,
        a
    );
    assert!(s.operator().line_identity("u1").await.unwrap().is_some());
}

#[tokio::test]
async fn release_leaves_no_departure_and_group_can_be_reclaimed() {
    let s = Store::open_in_memory().await.unwrap();
    let a = tenant(&s, "a", "ua").await;
    let b = tenant(&s, "b", "ub").await;
    let c = gcode(&s, a, "ua", t0()).await;
    redeem_g(&s, &c, "g1", MAX, PER, t0()).await;
    let c = gcode(&s, a, "ua", t0()).await;
    redeem_g(&s, &c, "g2", MAX, PER, t0()).await;
    assert!(
        s.operator()
            .pending_line_departures()
            .await
            .unwrap()
            .is_empty()
    );
    // Another tenant cannot release it.
    assert!(!s.tenant(b).release_line_group("g1").await.unwrap());
    assert!(s.tenant(a).release_line_group("g1").await.unwrap());
    assert!(!s.tenant(a).release_line_group("g1").await.unwrap());
    assert!(s.tenant(a).line_group_claim("g1").await.unwrap().is_none());
    // The OA stays: no departure is pending.
    assert!(
        s.operator()
            .pending_line_departures()
            .await
            .unwrap()
            .is_empty()
    );
    // Claimed again by B.
    let cb = gcode(&s, b, "ub", t0()).await;
    assert_eq!(
        redeem_g(&s, &cb, "g1", MAX, PER, t0()).await,
        GroupRedeem::Claimed { tenant: b }
    );
    assert!(s.tenant(b).line_group_claim("g1").await.unwrap().is_some());
    assert!(
        s.operator()
            .pending_line_departures()
            .await
            .unwrap()
            .is_empty()
    );
    // Tenant deletion still records departures; then clear.
    s.tenant(a).delete_tenant().await.unwrap();
    assert_eq!(
        s.operator().pending_line_departures().await.unwrap(),
        vec!["g2".to_string()]
    );
    s.operator()
        .clear_line_departures(&["g2".to_string()])
        .await
        .unwrap();
    assert!(
        s.operator()
            .pending_line_departures()
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn remove_by_group_returns_tenant_and_no_departure() {
    let s = Store::open_in_memory().await.unwrap();
    let a = tenant(&s, "a", "ua").await;
    let c = gcode(&s, a, "ua", t0()).await;
    redeem_g(&s, &c, "g1", MAX, PER, t0()).await;
    assert_eq!(
        s.operator().remove_line_claim_by_group("g1").await.unwrap(),
        Some(a)
    );
    assert_eq!(
        s.operator().remove_line_claim_by_group("g1").await.unwrap(),
        None
    );
    assert!(s.tenant(a).line_group_claims().await.unwrap().is_empty());
    assert!(
        s.operator()
            .pending_line_departures()
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(s.operator().line_group_count().await.unwrap(), 0);
}

#[tokio::test]
async fn rename_group_only_for_holder() {
    let s = Store::open_in_memory().await.unwrap();
    let a = tenant(&s, "a", "ua").await;
    let b = tenant(&s, "b", "ub").await;
    let c = gcode(&s, a, "ua", t0()).await;
    redeem_g(&s, &c, "g1", MAX, PER, t0()).await;
    assert!(!s.tenant(b).rename_line_group("g1", "X").await.unwrap());
    assert!(s.tenant(a).rename_line_group("g1", "New").await.unwrap());
    assert_eq!(
        s.tenant(a)
            .line_group_claim("g1")
            .await
            .unwrap()
            .unwrap()
            .group_name,
        "New"
    );
}

fn push(
    agent: Option<AgentKey>,
    kind: LineTargetKind,
    objs: u8,
    members: Option<u32>,
    at: DateTime<Utc>,
) -> NewLinePush {
    NewLinePush {
        agent_key: agent,
        target_kind: kind,
        reason: LinePushReason::RunTimeout,
        message_objects: objs,
        group_members: members,
        at,
    }
}

fn find(v: &[LinePushSummary], k: Option<AgentKey>) -> &LinePushSummary {
    v.iter().find(|x| x.agent_key == k).expect("agent entry")
}

#[tokio::test]
async fn push_usage_summary_and_isolation() {
    let s = Store::open_in_memory().await.unwrap();
    let a = tenant(&s, "a", "ua").await;
    let b = tenant(&s, "b", "ub").await;
    let k1 = AgentKey::random();
    let k2 = AgentKey::random();
    let ta = s.tenant(a);
    let g = LineTargetKind::Group;
    let u = LineTargetKind::User;
    ta.record_line_push(&push(Some(k1), g, 2, Some(10), t0()))
        .await
        .unwrap();
    ta.record_line_push(&push(Some(k1), g, 1, None, t0()))
        .await
        .unwrap();
    ta.record_line_push(&push(Some(k1), u, 3, None, t0()))
        .await
        .unwrap();
    ta.record_line_push(&push(Some(k2), g, 5, Some(4), t0()))
        .await
        .unwrap();
    ta.record_line_push(&push(None, u, 1, None, t0()))
        .await
        .unwrap();
    // Outside the period.
    ta.record_line_push(&push(Some(k1), u, 1, None, t0() - Duration::days(40)))
        .await
        .unwrap();
    s.tenant(b)
        .record_line_push(&NewLinePush {
            reason: LinePushReason::Schedule,
            ..push(Some(k1), g, 4, Some(100), t0())
        })
        .await
        .unwrap();

    let from = t0() - Duration::days(1);
    let to = t0() + Duration::days(1);
    let sum = ta.line_push_summary(from, to).await.unwrap();
    assert_eq!(sum.len(), 3);
    let s1 = find(&sum, Some(k1));
    assert_eq!(
        (s1.pushes, s1.message_objects, s1.estimated_recipients),
        (3, 6, 2 * 10 + 1 + 3)
    );
    let s2 = find(&sum, Some(k2));
    assert_eq!(
        (s2.pushes, s2.message_objects, s2.estimated_recipients),
        (1, 5, 20)
    );
    let sn = find(&sum, None);
    assert_eq!(
        (sn.pushes, sn.message_objects, sn.estimated_recipients),
        (1, 1, 1)
    );
    assert!(sum.last().unwrap().agent_key.is_none(), "None sorts last");

    let sb = s.tenant(b).line_push_summary(from, to).await.unwrap();
    assert_eq!(sb.len(), 1);
    assert_eq!(
        (
            sb[0].pushes,
            sb[0].message_objects,
            sb[0].estimated_recipients
        ),
        (1, 4, 400)
    );

    // `to` is exclusive.
    let none = ta.line_push_summary(from, t0()).await.unwrap();
    assert!(none.is_empty());
    // Operator view groups by tenant.
    let all = s
        .operator()
        .line_push_usage_by_tenant(from, to)
        .await
        .unwrap();
    assert_eq!(all.iter().filter(|(t, _)| *t == a).count(), 3);
    assert_eq!(all.iter().filter(|(t, _)| *t == b).count(), 1);
}

#[tokio::test]
async fn delete_tenant_removes_claims_codes_keeps_line_identities_and_push_usage() {
    let s = Store::open_in_memory().await.unwrap();
    let a = tenant(&s, "a", "ua").await;
    let b = tenant(&s, "b", "ub").await;
    for g in ["g1", "g2"] {
        let c = gcode(&s, a, "ua", t0()).await;
        redeem_g(&s, &c, g, MAX, PER, t0()).await;
    }
    line_owner(&s, a, "u1").await;
    let unused_g = gcode(&s, a, "ua", t0()).await;
    s.tenant(a)
        .record_line_push(&push(None, LineTargetKind::Group, 2, Some(5), t0()))
        .await
        .unwrap();
    s.operator().mark_deleting(a).await.unwrap();
    s.tenant(a).delete_tenant().await.unwrap();

    assert!(s.operator().line_group_owner("g1").await.unwrap().is_none());
    assert!(s.operator().line_group_owner("g2").await.unwrap().is_none());
    // A LINE identity belongs to the person, not the tenant (line-channel
    // 「停權與刪除租戶時的 LINE 資料」).
    assert!(s.operator().line_identity("u1").await.unwrap().is_some());
    assert_eq!(s.operator().line_group_count().await.unwrap(), 0);
    let mut dep = s.operator().pending_line_departures().await.unwrap();
    dep.sort();
    assert_eq!(dep, vec!["g1".to_string(), "g2".to_string()]);
    // Unused codes are gone: invalid for anyone.
    assert_eq!(
        redeem_g(&s, &unused_g, "g9", MAX, PER, t0()).await,
        GroupRedeem::Invalid
    );
    // Groups can be reclaimed by others.
    let cb = gcode(&s, b, "ub", t0()).await;
    assert_eq!(
        redeem_g(&s, &cb, "g1", MAX, PER, t0()).await,
        GroupRedeem::Claimed { tenant: b }
    );
    // Push usage survives.
    let all = s
        .operator()
        .line_push_usage_by_tenant(t0() - Duration::days(1), t0() + Duration::days(1))
        .await
        .unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].0, a);
    assert_eq!(all[0].1.pushes, 1);
    assert_eq!(all[0].1.estimated_recipients, 10);
}
