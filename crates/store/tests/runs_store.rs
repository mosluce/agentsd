//! run-cost-trace tasks 1.2-1.4: run records, the per-run usage listing and
//! the per-run usage lookup.

use std::path::Path;

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentKey, RunId, TenantId};
use agents_store::{
    AgentDefinition, CallKind, CredentialSource, NewRun, RUNS_PAGE_SIZE, RunResultKind, Store,
    StoreError, TenantStore, TriggerKind, UsageMeta, UsageRecord,
};
use chrono::{TimeZone, Utc};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};

fn def(slug: &str) -> AgentDefinition {
    AgentDefinition {
        slug: AgentId::new(slug).unwrap(),
        name: format!("Agent {slug}"),
        model: "claude-test".into(),
        effort: Effort::default(),
        network: NetworkMode::default(),
        instructions: "x".into(),
        connectors: vec![],
        resources: None,
        disabled: false,
    }
}

struct Env {
    _dir: tempfile::TempDir,
    store: Store,
    raw: SqlitePool,
}

async fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agents.db");
    let store = Store::open(&path).await.unwrap();
    let raw = raw_pool(&path).await;
    Env {
        _dir: dir,
        store,
        raw,
    }
}

async fn raw_pool(path: &Path) -> SqlitePool {
    SqlitePool::connect_with(SqliteConnectOptions::new().filename(path))
        .await
        .unwrap()
}

async fn tenant(store: &Store, name: &str) -> TenantStore {
    let id: TenantId = store
        .operator()
        .create_tenant(name, "owner")
        .await
        .unwrap()
        .id;
    store.tenant(id)
}

fn new_run(agent: AgentKey) -> NewRun {
    NewRun {
        run_id: RunId::new(),
        agent_key: agent,
        conversation_id: None,
        channel_kind: Some("line".into()),
        trigger: TriggerKind::Message,
        schedule_id: None,
        trace_path: None,
    }
}

fn usage(agent: AgentKey, run: RunId, cost: u64) -> UsageRecord {
    UsageRecord {
        agent_key: agent,
        conversation_id: None,
        run_id: run,
        provider: "bedrock".to_owned(),
        model: "claude-test".to_owned(),
        input_tokens: 10,
        output_tokens: 5,
        cache_creation_tokens: 2,
        cache_read_tokens: 3,
        cost_micros: cost,
    }
}

fn tenant_meta() -> UsageMeta {
    UsageMeta {
        source: CredentialSource::Tenant,
        priced: true,
    }
}

async fn set_started(raw: &SqlitePool, run: RunId, at: &str) {
    sqlx::query("UPDATE runs SET started_at = ? WHERE run_id = ?")
        .bind(at)
        .bind(run.to_string())
        .execute(raw)
        .await
        .unwrap();
}

#[tokio::test]
async fn start_and_finish_fill_the_record_and_finish_is_once_only() {
    let e = env().await;
    let ts = tenant(&e.store, "A").await;
    let agent = ts.create_agent(def("writer")).await.unwrap().key;
    let mut new = new_run(agent);
    new.trace_path = Some("runs/t/a/2026-11-19/x.jsonl".into());
    ts.start_agent_run(&new).await.unwrap();

    let op = e.store.operator();
    let run = op.get_run(&new.run_id.to_string()).await.unwrap().unwrap();
    assert_eq!(run.result, RunResultKind::Running);
    assert_eq!(run.ended_at, None);
    assert_eq!(run.model_calls, 0);
    assert_eq!(run.trigger, TriggerKind::Message);
    assert_eq!(run.channel_kind.as_deref(), Some("line"));
    assert_eq!(run.agent_slug.as_ref().unwrap().as_str(), "writer");
    assert_eq!(
        run.trace_path.as_deref(),
        Some("runs/t/a/2026-11-19/x.jsonl")
    );
    assert_eq!(run.tenant_id, ts.tenant_id());

    // Starting the same run twice conflicts.
    assert!(matches!(
        ts.start_agent_run(&new).await,
        Err(StoreError::Conflict(_))
    ));

    assert!(
        ts.finish_agent_run(new.run_id, RunResultKind::Reply, 3)
            .await
            .unwrap()
    );
    let done = op.get_run(&new.run_id.to_string()).await.unwrap().unwrap();
    assert_eq!(done.result, RunResultKind::Reply);
    assert_eq!(done.model_calls, 3);
    assert!(done.ended_at.is_some());

    // A second finish changes nothing.
    assert!(
        !ts.finish_agent_run(new.run_id, RunResultKind::ProviderError, 9)
            .await
            .unwrap()
    );
    let again = op.get_run(&new.run_id.to_string()).await.unwrap().unwrap();
    assert_eq!(again.result, RunResultKind::Reply);
    assert_eq!(again.model_calls, 3);
    assert_eq!(again.ended_at, done.ended_at);

    assert!(op.get_run("nope").await.unwrap().is_none());
}

#[tokio::test]
async fn another_tenant_cannot_finish_a_run() {
    let e = env().await;
    let a = tenant(&e.store, "A").await;
    let b = tenant(&e.store, "B").await;
    let agent = a.create_agent(def("writer")).await.unwrap().key;
    let new = new_run(agent);
    a.start_agent_run(&new).await.unwrap();
    assert!(
        !b.finish_agent_run(new.run_id, RunResultKind::Reply, 1)
            .await
            .unwrap()
    );
    let run = e
        .store
        .operator()
        .get_run(&new.run_id.to_string())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(run.result, RunResultKind::Running);
}

#[tokio::test]
async fn mark_interrupted_runs_only_touches_running_rows() {
    let e = env().await;
    let ts = tenant(&e.store, "A").await;
    let agent = ts.create_agent(def("writer")).await.unwrap().key;
    let running = new_run(agent);
    let finished = new_run(agent);
    ts.start_agent_run(&running).await.unwrap();
    ts.start_agent_run(&finished).await.unwrap();
    ts.finish_agent_run(finished.run_id, RunResultKind::Empty, 1)
        .await
        .unwrap();

    let op = e.store.operator();
    assert_eq!(op.mark_interrupted_runs().await.unwrap(), 1);
    let r = op
        .get_run(&running.run_id.to_string())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(r.result, RunResultKind::Interrupted);
    assert!(r.ended_at.is_some());
    let f = op
        .get_run(&finished.run_id.to_string())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(f.result, RunResultKind::Empty);
    assert_eq!(op.mark_interrupted_runs().await.unwrap(), 0);
}

#[tokio::test]
async fn result_and_trigger_strings_round_trip() {
    for r in RunResultKind::ALL {
        assert_eq!(RunResultKind::parse(r.as_str()), Some(r));
    }
    assert_eq!(RunResultKind::parse("bogus"), None);
    assert_eq!(TriggerKind::parse("schedule"), Some(TriggerKind::Schedule));
    assert_eq!(CallKind::parse("compaction"), Some(CallKind::Compaction));
}

#[tokio::test]
async fn runs_with_usage_aggregates_filters_and_isolates() {
    let e = env().await;
    let a = tenant(&e.store, "A").await;
    let b = tenant(&e.store, "B").await;
    let w = a.create_agent(def("writer")).await.unwrap().key;
    let r = a.create_agent(def("reader")).await.unwrap().key;
    let bw = b.create_agent(def("writer")).await.unwrap().key;

    // Platform run with a turn and a compaction.
    let platform = new_run(w);
    a.start_agent_run(&platform).await.unwrap();
    a.record_usage(&usage(w, platform.run_id, 100))
        .await
        .unwrap();
    a.record_usage_kind(
        &usage(w, platform.run_id, 40),
        UsageMeta::default(),
        CallKind::Compaction,
    )
    .await
    .unwrap();
    // Own-key run: usage but no platform cost.
    let own = new_run(r);
    a.start_agent_run(&own).await.unwrap();
    a.record_usage_with(&usage(r, own.run_id, 77), tenant_meta())
        .await
        .unwrap();
    // A run that never called the model.
    let empty = new_run(w);
    a.start_agent_run(&empty).await.unwrap();
    a.finish_agent_run(empty.run_id, RunResultKind::QuotaExhausted, 0)
        .await
        .unwrap();
    // Another tenant's run, plus a run of this tenant outside the month.
    let other = new_run(bw);
    b.start_agent_run(&other).await.unwrap();
    b.record_usage(&usage(bw, other.run_id, 5)).await.unwrap();
    let old = new_run(w);
    a.start_agent_run(&old).await.unwrap();

    set_started(&e.raw, platform.run_id, "2026-11-10T10:00:00Z").await;
    set_started(&e.raw, own.run_id, "2026-11-20T10:00:00Z").await;
    set_started(&e.raw, empty.run_id, "2026-11-01T00:00:00Z").await;
    set_started(&e.raw, other.run_id, "2026-11-12T00:00:00Z").await;
    set_started(&e.raw, old.run_id, "2026-10-31T23:59:59Z").await;

    let nov = Utc.with_ymd_and_hms(2026, 11, 15, 12, 0, 0).unwrap();
    let page = a.runs_with_usage(nov, None, 1).await.unwrap();
    assert_eq!(page.total, 3);
    assert_eq!(page.page, 1);
    assert_eq!(page.page_size, RUNS_PAGE_SIZE);
    let ids: Vec<_> = page.runs.iter().map(|x| x.run.run_id.clone()).collect();
    // Newest first; the 11-01 00:00:00 boundary run is in, 10-31 23:59:59 is out.
    assert_eq!(
        ids,
        [
            own.run_id.to_string(),
            platform.run_id.to_string(),
            empty.run_id.to_string()
        ]
    );

    let own_row = &page.runs[0];
    assert_eq!(own_row.usage.usage_calls, 1);
    assert!(!own_row.usage.has_platform_usage);
    assert_eq!(own_row.usage.platform_cost_micros, 0);

    let plat_row = &page.runs[1];
    assert_eq!(plat_row.usage.usage_calls, 2);
    assert_eq!(plat_row.usage.input_tokens, 20);
    assert_eq!(plat_row.usage.output_tokens, 10);
    assert_eq!(plat_row.usage.cache_creation_tokens, 4);
    assert_eq!(plat_row.usage.cache_read_tokens, 6);
    assert_eq!(plat_row.usage.platform_cost_micros, 140);
    assert!(plat_row.usage.has_platform_usage);

    let empty_row = &page.runs[2];
    assert_eq!(empty_row.run.result, RunResultKind::QuotaExhausted);
    assert_eq!(empty_row.usage.usage_calls, 0);
    assert!(!empty_row.usage.has_platform_usage);

    // Agent filter.
    let only_r = a.runs_with_usage(nov, Some(r), 1).await.unwrap();
    assert_eq!(only_r.total, 1);
    assert_eq!(only_r.runs[0].run.run_id, own.run_id.to_string());

    // The previous month holds only the boundary run; the other tenant sees
    // only its own.
    let oct = Utc.with_ymd_and_hms(2026, 10, 5, 0, 0, 0).unwrap();
    let prev = a.runs_with_usage(oct, None, 1).await.unwrap();
    assert_eq!(prev.runs.len(), 1);
    assert_eq!(prev.runs[0].run.run_id, old.run_id.to_string());
    let theirs = b.runs_with_usage(nov, None, 1).await.unwrap();
    assert_eq!(theirs.total, 1);
    assert_eq!(theirs.runs[0].run.run_id, other.run_id.to_string());
    // B cannot filter by A's agent.
    assert_eq!(b.runs_with_usage(nov, Some(w), 1).await.unwrap().total, 0);
}

#[tokio::test]
async fn runs_with_usage_pages_by_fifty() {
    let e = env().await;
    let ts = tenant(&e.store, "A").await;
    let agent = ts.create_agent(def("writer")).await.unwrap().key;
    for i in 0..55 {
        let n = new_run(agent);
        ts.start_agent_run(&n).await.unwrap();
        set_started(&e.raw, n.run_id, &format!("2026-11-02T00:00:{i:02}Z")).await;
    }
    let nov = Utc.with_ymd_and_hms(2026, 11, 15, 0, 0, 0).unwrap();
    let p1 = ts.runs_with_usage(nov, None, 1).await.unwrap();
    assert_eq!((p1.runs.len(), p1.total), (50, 55));
    let p2 = ts.runs_with_usage(nov, None, 2).await.unwrap();
    assert_eq!(p2.runs.len(), 5);
    assert!(p1.runs[49].run.started_at > p2.runs[0].run.started_at);
    assert!(
        ts.runs_with_usage(nov, None, 3)
            .await
            .unwrap()
            .runs
            .is_empty()
    );
    // Page 0 is treated as the first page.
    assert_eq!(ts.runs_with_usage(nov, None, 0).await.unwrap().page, 1);
}

#[tokio::test]
async fn run_usage_lists_every_row_of_one_run() {
    let e = env().await;
    let a = tenant(&e.store, "A").await;
    let w = a.create_agent(def("writer")).await.unwrap().key;
    let run = RunId::new();
    a.record_usage(&usage(w, run, 100)).await.unwrap();
    a.record_usage_with(&usage(w, run, 0), tenant_meta())
        .await
        .unwrap();
    a.record_usage_kind(
        &usage(w, run, 40),
        UsageMeta::default(),
        CallKind::Compaction,
    )
    .await
    .unwrap();
    // Another run's usage is not returned.
    a.record_usage(&usage(w, RunId::new(), 1)).await.unwrap();

    let rows = e
        .store
        .operator()
        .run_usage(&run.to_string())
        .await
        .unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].call_kind, CallKind::Turn);
    assert_eq!(rows[0].credential_source, CredentialSource::Platform);
    assert_eq!(rows[0].cost_micros, 100);
    assert_eq!(rows[0].agent_key, w);
    assert_eq!(rows[0].input_tokens, 10);
    assert_eq!(rows[1].credential_source, CredentialSource::Tenant);
    assert_eq!(rows[2].call_kind, CallKind::Compaction);
    assert!(
        e.store
            .operator()
            .run_usage("unknown")
            .await
            .unwrap()
            .is_empty()
    );
}
