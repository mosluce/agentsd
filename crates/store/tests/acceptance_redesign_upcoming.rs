//! Acceptance (console-visual-redesign, design D4): the tenant-scoped
//! "upcoming schedules" query. Black box through `TenantStore`: only this
//! tenant's unpaused schedules, soonest `next_run_at` first (ties by id),
//! across all of the tenant's agents.

use agents_core::AgentId;
use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_store::{AgentDefinition, NewSchedule, Store};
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
    Utc.with_ymd_and_hms(2026, 11, 12, 0, 0, 0).unwrap()
}

fn sched(at: DateTime<Utc>, prompt: &str) -> NewSchedule {
    NewSchedule {
        cron: "0 9 * * *".into(),
        timezone: "UTC".into(),
        prompt: prompt.into(),
        channel_kind: "discord".into(),
        channel_key: "chan".into(),
        next_run_at: at,
        created_by: "admin".into(),
    }
}

#[tokio::test]
async fn upcoming_is_sorted_unpaused_and_tenant_scoped() {
    let store = Store::open_in_memory().await.unwrap();
    let op = store.operator();
    let ta = op.create_tenant("A", "owner-a").await.unwrap();
    let tb = op.create_tenant("B", "owner-b").await.unwrap();
    let a = store.tenant(ta.id);
    let b = store.tenant(tb.id);
    let a1 = a.create_agent(def("one")).await.unwrap().key;
    let a2 = a.create_agent(def("two")).await.unwrap().key;
    let b1 = b.create_agent(def("one")).await.unwrap().key;

    // Inserted out of order, across two agents.
    a.create_schedule(a1, sched(t0() + Duration::hours(5), "a-5"))
        .await
        .unwrap();
    a.create_schedule(a2, sched(t0() + Duration::hours(1), "a-1"))
        .await
        .unwrap();
    a.create_schedule(a1, sched(t0() + Duration::hours(3), "a-3"))
        .await
        .unwrap();
    let paused = a
        .create_schedule(a2, sched(t0(), "a-paused"))
        .await
        .unwrap();
    assert!(a.set_schedule_paused(a2, paused.id, true).await.unwrap());
    // Tenant B has the soonest run of all.
    b.create_schedule(b1, sched(t0() - Duration::hours(1), "b-early"))
        .await
        .unwrap();

    let up = a.upcoming_schedules().await.unwrap();
    let prompts: Vec<&str> = up.iter().map(|s| s.prompt.as_str()).collect();
    assert_eq!(prompts, ["a-1", "a-3", "a-5"]);
    assert!(up.iter().all(|s| s.tenant_id == ta.id && !s.paused));
    assert!(up.iter().any(|s| s.agent_key == a1) && up.iter().any(|s| s.agent_key == a2));

    let up_b = b.upcoming_schedules().await.unwrap();
    assert_eq!(up_b.len(), 1);
    assert_eq!(up_b[0].prompt, "b-early");
    assert_eq!(up_b[0].tenant_id, tb.id);

    // Resuming brings it back, at the front.
    assert!(a.set_schedule_paused(a2, paused.id, false).await.unwrap());
    let up = a.upcoming_schedules().await.unwrap();
    assert_eq!(up[0].prompt, "a-paused");
    assert_eq!(up.len(), 4);
}

#[tokio::test]
async fn upcoming_ties_are_ordered_by_id_and_not_truncated() {
    let store = Store::open_in_memory().await.unwrap();
    let t = store
        .operator()
        .create_tenant("A", "owner-a")
        .await
        .unwrap();
    let ts = store.tenant(t.id);
    let k = ts.create_agent(def("one")).await.unwrap().key;
    for i in 0..8 {
        ts.create_schedule(k, sched(t0() + Duration::minutes(10), &format!("p{i}")))
            .await
            .unwrap();
    }
    let up = ts.upcoming_schedules().await.unwrap();
    // Not limited at the store level (design D4: the web layer drops
    // disabled agents before taking 5).
    assert_eq!(up.len(), 8);
    let ids: Vec<String> = up.iter().map(|s| s.id.0.to_string()).collect();
    let mut sorted = ids.clone();
    sorted.sort();
    assert_eq!(ids, sorted, "ties ordered by id");
    // Changing next run reorders.
    let last = up.last().unwrap().id;
    assert!(ts.set_schedule_next_run(k, last, t0()).await.unwrap());
    assert_eq!(ts.upcoming_schedules().await.unwrap()[0].id, last);
}
