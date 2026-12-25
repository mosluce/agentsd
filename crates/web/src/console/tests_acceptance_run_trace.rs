//! Blind acceptance tests for the web-console requirement 查看每次執行的用量
//! (run-cost-trace), written from the spec scenarios and design.md only.

use agents_core::TenantId;
use agents_store::{
    CredentialSource, MessageRole, NewRun, RunResultKind, ScheduleId, TriggerKind, UsageMeta,
    UsageRecord,
};

use super::*;

fn nr(
    key: agents_core::AgentKey,
    trigger: TriggerKind,
    schedule: Option<ScheduleId>,
    conv: Option<agents_store::ConversationId>,
) -> NewRun {
    NewRun {
        run_id: agents_core::RunId::new(),
        agent_key: key,
        conversation_id: conv,
        channel_kind: Some("line".into()),
        trigger,
        schedule_id: schedule,
        trace_path: None,
    }
}

fn rid(r: &NewRun) -> String {
    r.run_id.0.hyphenated().to_string()
}

fn urec(key: agents_core::AgentKey, r: &NewRun, cost: u64) -> UsageRecord {
    UsageRecord {
        run_id: r.run_id,
        ..usage(key, cost, 4_321)
    }
}

async fn setup() -> (
    Harness,
    Browser,
    TenantId,
    agents_core::AgentKey,
    agents_core::AgentKey,
) {
    let h = Harness::new().await;
    h.clock.set(Utc::now());
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    create_agent(&mut b, ws, "Assistant", "assistant").await;
    create_agent(&mut b, ws, "Other", "other").await;
    let a = h.agent(ws, "assistant").unwrap().key;
    let o = h.agent(ws, "other").unwrap().key;
    (h, b, ws, a, o)
}

#[tokio::test]
async fn rt_list_newest_first_with_paging() {
    let (h, mut b, ws, a, _o) = setup().await;
    let ts = h.store.tenant(ws);
    let mut ids = vec![];
    for _ in 0..120 {
        let r = nr(a, TriggerKind::Message, None, None);
        ts.start_agent_run(&r).await.unwrap();
        ts.record_usage(&urec(a, &r, 1_000)).await.unwrap();
        ts.finish_agent_run(r.run_id, RunResultKind::Reply, 1)
            .await
            .unwrap();
        ids.push(rid(&r));
    }
    let p1 = b.get(&format!("/console/w/{ws}/usage")).await;
    assert_eq!(p1.status, StatusCode::OK);
    // Newest first: the last-started run appears before the earlier one.
    assert_eq!(p1.body.matches("data-copy=\"").count(), 50);
    assert!(p1.body.contains("rel=\"next\""));
    let p2 = b.get(&format!("/console/w/{ws}/usage?page=2")).await;
    let p3 = b.get(&format!("/console/w/{ws}/usage?page=3")).await;
    assert_eq!(p2.body.matches("data-copy=\"").count(), 50);
    assert_eq!(p3.body.matches("data-copy=\"").count(), 20);
    // Every run appears on exactly one page.
    for id in &ids {
        let n = [&p1, &p2, &p3]
            .iter()
            .filter(|p| p.body.contains(id.as_str()))
            .count();
        assert_eq!(n, 1, "{id}");
    }
    assert!(p1.body.contains("LINE"));
}

#[tokio::test]
async fn rt_agent_filter() {
    let (h, mut b, ws, a, o) = setup().await;
    let ts = h.store.tenant(ws);
    let ra = nr(a, TriggerKind::Message, None, None);
    let ro = nr(o, TriggerKind::Message, None, None);
    for r in [&ra, &ro] {
        ts.start_agent_run(r).await.unwrap();
    }
    let page = b
        .get(&format!("/console/w/{ws}/usage?agent=assistant"))
        .await;
    assert!(page.body.contains(&rid(&ra)));
    assert!(!page.body.contains(&rid(&ro)));
}

#[tokio::test]
async fn rt_own_key_run_shows_no_cost() {
    let (h, mut b, ws, a, _o) = setup().await;
    let ts = h.store.tenant(ws);
    let r = nr(a, TriggerKind::Message, None, None);
    ts.start_agent_run(&r).await.unwrap();
    ts.record_usage_with(
        &urec(a, &r, 987_000),
        UsageMeta {
            source: CredentialSource::Tenant,
            priced: true,
        },
    )
    .await
    .unwrap();
    ts.finish_agent_run(r.run_id, RunResultKind::Reply, 1)
        .await
        .unwrap();
    let page = b.get(&format!("/console/w/{ws}/usage")).await;
    assert!(page.body.contains(&rid(&r)));
    assert!(!page.body.contains("$0.99"), "own-key cost amount shown");
    assert!(!page.body.contains("0.987"));
    // Tokens are still shown.
    assert!(page.body.contains("4.3K") || page.body.contains("4,321"));
}

#[tokio::test]
async fn rt_deleted_schedule_without_prompt() {
    let (h, mut b, ws, a, _o) = setup().await;
    let ts = h.store.tenant(ws);
    let sched = ts
        .create_schedule(
            a,
            agents_store::NewSchedule {
                cron: "0 9 * * *".into(),
                timezone: "UTC".into(),
                prompt: "MARKER-SCHEDULE-PROMPT-XYZ".into(),
                channel_kind: "discord".into(),
                channel_key: "1".into(),
                next_run_at: h.clock.now() + Duration::days(1),
                created_by: "test".into(),
            },
        )
        .await
        .unwrap();
    let r = nr(a, TriggerKind::Schedule, Some(sched.id), None);
    ts.start_agent_run(&r).await.unwrap();
    ts.finish_agent_run(r.run_id, RunResultKind::Reply, 0)
        .await
        .unwrap();
    ts.delete_schedule(a, sched.id).await.unwrap();
    let tr = Tr::new(Lang::En);
    let page = b.get(&format!("/console/w/{ws}/usage")).await;
    assert!(has(&page.body, &tr.t("usage-run-trigger-schedule-deleted")));
    assert!(!page.body.contains("MARKER-SCHEDULE-PROMPT-XYZ"));
}

#[tokio::test]
async fn rt_quota_exhausted_zero_calls() {
    let (h, mut b, ws, a, _o) = setup().await;
    let ts = h.store.tenant(ws);
    let r = nr(a, TriggerKind::Message, None, None);
    ts.start_agent_run(&r).await.unwrap();
    ts.finish_agent_run(r.run_id, RunResultKind::QuotaExhausted, 0)
        .await
        .unwrap();
    let tr = Tr::new(Lang::En);
    let page = b.get(&format!("/console/w/{ws}/usage")).await;
    assert!(page.body.contains(&rid(&r)));
    assert!(has(&page.body, &tr.t("usage-run-result-quota-exhausted")));
    let start = page.body.find(&rid(&r)).unwrap();
    let row_start = page.body[..start].rfind("<tr").unwrap();
    let row_end = start + page.body[start..].find("</tr>").unwrap();
    let row = &page.body[row_start..row_end];
    assert!(row.contains(">0<"), "row: {row}");
}

#[tokio::test]
async fn rt_full_run_id_copyable() {
    let (h, mut b, ws, a, _o) = setup().await;
    let ts = h.store.tenant(ws);
    let r = nr(a, TriggerKind::Message, None, None);
    ts.start_agent_run(&r).await.unwrap();
    let page = b.get(&format!("/console/w/{ws}/usage")).await;
    let id = rid(&r);
    assert_eq!(id.len(), 36);
    assert!(page.body.contains(&format!("data-copy=\"{id}\"")));
}

#[tokio::test]
async fn rt_other_tenant_never_listed_and_no_message_text() {
    let (h, mut b, ws, a, _o) = setup().await;
    let theirs = h.workspace("Theirs", OTHER).await;
    let mut them = h.signed_in(OTHER, "Ken").await;
    create_agent(&mut them, theirs, "Spy", "spy").await;
    let s = h.agent(theirs, "spy").unwrap().key;
    let tts = h.store.tenant(theirs);
    let theirs_run = nr(s, TriggerKind::Message, None, None);
    tts.start_agent_run(&theirs_run).await.unwrap();
    tts.record_usage(&urec(s, &theirs_run, 5_000_000))
        .await
        .unwrap();

    let ts = h.store.tenant(ws);
    let astore = ts.agent(a).await.unwrap();
    let conv = astore.create_conversation("line", "u1").await.unwrap();
    astore
        .append_message(
            conv.id,
            MessageRole::User,
            &serde_json::json!([{"type":"text","text":"MARKER-USER-MESSAGE-QQQ"}]),
        )
        .await
        .unwrap();
    let r = nr(a, TriggerKind::Message, None, Some(conv.id));
    ts.start_agent_run(&r).await.unwrap();
    ts.record_usage(&urec(a, &r, 1_000)).await.unwrap();
    ts.finish_agent_run(r.run_id, RunResultKind::Reply, 1)
        .await
        .unwrap();

    let page = b.get(&format!("/console/w/{ws}/usage")).await;
    assert!(page.body.contains(&rid(&r)));
    assert!(!page.body.contains(&rid(&theirs_run)));
    assert!(!page.body.contains("MARKER-USER-MESSAGE-QQQ"));
}

#[tokio::test]
async fn rt_newest_first_order() {
    let (h, mut b, ws, a, _o) = setup().await;
    let ts = h.store.tenant(ws);
    let mut ids = vec![];
    for _ in 0..3 {
        let r = nr(a, TriggerKind::Message, None, None);
        ts.start_agent_run(&r).await.unwrap();
        ids.push(rid(&r));
        // started_at has one-second resolution.
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    }
    let page = b.get(&format!("/console/w/{ws}/usage")).await;
    let pos: Vec<usize> = ids.iter().map(|i| page.body.find(i).unwrap()).collect();
    assert!(pos[2] < pos[1] && pos[1] < pos[0], "{pos:?}");
}
