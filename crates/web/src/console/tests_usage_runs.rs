//! The usage page's per-run list (run-cost-trace tasks 5.1-5.3): rows,
//! agent filter, paging, tenant isolation, own-key cost, deleted schedules,
//! and the copy button's script under the console CSP.

use agents_store::{RunResultKind, TriggerKind, UsageMeta};

use super::*;

fn new_run(
    key: agents_core::AgentKey,
    trigger: TriggerKind,
    schedule: Option<agents_store::ScheduleId>,
) -> agents_store::NewRun {
    agents_store::NewRun {
        run_id: agents_core::RunId::new(),
        agent_key: key,
        conversation_id: None,
        channel_kind: Some("discord".into()),
        trigger,
        schedule_id: schedule,
        trace_path: None,
    }
}

fn run_usage(
    key: agents_core::AgentKey,
    run: &agents_store::NewRun,
    cost: u64,
) -> agents_store::UsageRecord {
    agents_store::UsageRecord {
        run_id: run.run_id,
        ..usage(key, cost, 4_321)
    }
}

fn full(run: &agents_store::NewRun) -> String {
    run.run_id.0.hyphenated().to_string()
}

#[tokio::test]
async fn usage_page_lists_runs_with_filter_paging_and_isolation() {
    let h = Harness::new().await;
    h.clock.set(Utc::now());
    let ws = h.workspace("Acme", OWNER).await;
    let theirs = h.workspace("Theirs", OTHER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let mut them = h.signed_in(OTHER, "Ken").await;
    let tr = Tr::new(Lang::En);
    create_agent(&mut b, ws, "Writer", "writer").await;
    create_agent(&mut b, ws, "Ops", "ops").await;
    create_agent(&mut them, theirs, "Their Agent", "spy").await;
    let (w, o, s) = (
        h.agent(ws, "writer").unwrap().key,
        h.agent(ws, "ops").unwrap().key,
        h.agent(theirs, "spy").unwrap().key,
    );
    let ts = h.store.tenant(ws);

    // A platform run with usage.
    let plat = new_run(w, TriggerKind::Message, None);
    ts.start_agent_run(&plat).await.unwrap();
    ts.record_usage(&run_usage(w, &plat, 1_230_000))
        .await
        .unwrap();
    ts.finish_agent_run(plat.run_id, RunResultKind::Reply, 1)
        .await
        .unwrap();
    // An own-key run: tokens but no cost.
    let own = new_run(o, TriggerKind::Message, None);
    ts.start_agent_run(&own).await.unwrap();
    ts.record_usage_with(
        &run_usage(o, &own, 777_000),
        UsageMeta {
            source: agents_store::CredentialSource::Tenant,
            priced: true,
        },
    )
    .await
    .unwrap();
    ts.finish_agent_run(own.run_id, RunResultKind::Reply, 1)
        .await
        .unwrap();
    // A run that never called the model.
    let quota = new_run(w, TriggerKind::Message, None);
    ts.start_agent_run(&quota).await.unwrap();
    ts.finish_agent_run(quota.run_id, RunResultKind::QuotaExhausted, 0)
        .await
        .unwrap();
    // Scheduled runs: one whose schedule is deleted afterwards, one whose
    // schedule remains (its prompt must not show).
    let mk = |cron: &str| agents_store::NewSchedule {
        cron: cron.into(),
        timezone: "UTC".into(),
        prompt: "SECRET-PROMPT-TEXT".into(),
        channel_kind: "discord".into(),
        channel_key: "1".into(),
        next_run_at: h.clock.now() + Duration::days(1),
        created_by: "test".into(),
    };
    let gone = ts.create_schedule(w, mk("0 9 * * *")).await.unwrap();
    let kept = ts.create_schedule(w, mk("30 7 * * 1")).await.unwrap();
    for sched in [&gone, &kept] {
        let r = new_run(w, TriggerKind::Schedule, Some(sched.id));
        ts.start_agent_run(&r).await.unwrap();
        ts.finish_agent_run(r.run_id, RunResultKind::Reply, 0)
            .await
            .unwrap();
    }
    ts.delete_schedule(w, gone.id).await.unwrap();
    // Another workspace's run.
    let other = new_run(s, TriggerKind::Message, None);
    h.store
        .tenant(theirs)
        .start_agent_run(&other)
        .await
        .unwrap();

    let page = b.get(&format!("/console/w/{ws}/usage")).await;
    assert_eq!(page.status, StatusCode::OK);
    let body = &page.body;
    assert!(has(body, &tr.t("usage-runs-title")));
    for r in [&plat, &own, &quota] {
        let id = full(r);
        assert!(body.contains(&format!("data-copy=\"{id}\"")), "{id}");
        assert!(body.contains(&id[..8]));
    }
    assert!(!body.contains(&full(&other)));
    assert!(has(body, &tr.t("usage-run-result-quota-exhausted")));
    assert!(has(body, &tr.t("usage-run-result-reply")));
    assert!(has(body, &tr.t("usage-run-trigger-schedule-deleted")));
    assert!(has(
        body,
        &tr.t1("usage-run-trigger-schedule", "cron", "30 7 * * 1")
    ));
    assert!(!body.contains("SECRET-PROMPT-TEXT"));
    assert!(has(body, &tr.t1("usage-runs-total", "count", 5)));
    // Own-key run: the cost column shows "—" with the explanation.
    assert!(has(body, &tr.t("usage-runs-cost-own-key")));
    assert!(!body.contains("$0.78"));
    assert!(body.contains("$1.23"));

    // Agent filter by slug.
    let page = b.get(&format!("/console/w/{ws}/usage?agent=ops")).await;
    assert!(page.body.contains(&full(&own)));
    assert!(!page.body.contains(&full(&plat)));
    assert!(has(&page.body, &tr.t1("usage-runs-total", "count", 1)));
    // A slug of another workspace is not a filter.
    let page = b.get(&format!("/console/w/{ws}/usage?agent=spy")).await;
    assert!(has(&page.body, &tr.t("usage-runs-agent-invalid")));
    assert!(page.body.contains(&full(&plat)));

    // Paging: 50 per page, newest first.
    for _ in 0..50 {
        let r = new_run(o, TriggerKind::Message, None);
        ts.start_agent_run(&r).await.unwrap();
        ts.finish_agent_run(r.run_id, RunResultKind::Reply, 0)
            .await
            .unwrap();
    }
    let p1 = b.get(&format!("/console/w/{ws}/usage")).await;
    assert!(has(
        &p1.body,
        &tr.t2("usage-runs-page", "page", 1, "pages", 2)
    ));
    assert!(p1.body.contains("rel=\"next\""));
    assert!(!p1.body.contains("rel=\"prev\""));
    let p2 = b.get(&format!("/console/w/{ws}/usage?page=2")).await;
    assert!(has(
        &p2.body,
        &tr.t2("usage-runs-page", "page", 2, "pages", 2)
    ));
    assert!(p2.body.contains("rel=\"prev\""));
    assert!(!p2.body.contains("rel=\"next\""));
    let count = |body: &str| body.matches("data-copy=\"").count();
    assert_eq!(count(&p1.body), 50);
    assert_eq!(count(&p2.body), 5);
}

#[tokio::test]
async fn usage_run_pager_keeps_the_agent_filter() {
    let h = Harness::new().await;
    h.clock.set(Utc::now());
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    create_agent(&mut b, ws, "Ops", "ops").await;
    let o = h.agent(ws, "ops").unwrap().key;
    let ts = h.store.tenant(ws);
    for _ in 0..51 {
        let r = new_run(o, TriggerKind::Message, None);
        ts.start_agent_run(&r).await.unwrap();
    }
    let page = b.get(&format!("/console/w/{ws}/usage?agent=ops")).await;
    assert!(
        page.body.contains("agent=ops&#38;page=2"),
        "pager link loses the agent filter"
    );
}

#[tokio::test]
async fn usage_run_copy_button_uses_the_console_script_not_inline_script() {
    let h = Harness::new().await;
    h.clock.set(Utc::now());
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    create_agent(&mut b, ws, "Writer", "writer").await;
    let w = h.agent(ws, "writer").unwrap().key;
    // Without runs nothing loads the script.
    let empty = b.get(&format!("/console/w/{ws}/usage")).await;
    assert!(!empty.body.contains("runs.js"));
    let ts = h.store.tenant(ws);
    let r = new_run(w, TriggerKind::Message, None);
    ts.start_agent_run(&r).await.unwrap();
    ts.finish_agent_run(r.run_id, RunResultKind::Reply, 0)
        .await
        .unwrap();
    let page = b.get(&format!("/console/w/{ws}/usage")).await;
    assert!(
        page.body
            .contains("<script src=\"/console/static/runs.js?v=")
    );
    // Only external same-origin scripts; no inline script or handlers.
    assert!(!page.body.contains("<script>"));
    assert!(!page.body.contains("onclick"));
    let csp = csp_directives(&page);
    assert_eq!(csp["script-src"], "'self'");
    assert!(!csp["script-src"].contains("unsafe-inline"));
    let js = b.get("/console/static/runs.js").await;
    assert_eq!(js.status, StatusCode::OK);
    assert!(js.body.contains("data-copy"));
    assert!(!js.body.contains("eval("));
}
