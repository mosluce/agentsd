//! Blind acceptance tests for run-trace / web-console run listing (store level).

use std::path::Path;

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentKey, RunId, TenantId};
use agents_store::{
    AgentDefinition, CredentialSource, NewRun, RunResultKind, ScheduleId, Store, TenantStore,
    TriggerKind, UsageMeta, UsageRecord,
};
use chrono::{TimeZone, Utc};
use sqlx::Row;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};

fn def(slug: &str) -> AgentDefinition {
    AgentDefinition {
        slug: AgentId::new(slug).unwrap(),
        name: slug.into(),
        model: "m".into(),
        effort: Effort::default(),
        network: NetworkMode::default(),
        instructions: "secret instructions".into(),
        connectors: vec![],
        resources: None,
        disabled: false,
    }
}

async fn raw(path: &Path) -> SqlitePool {
    SqlitePool::connect_with(SqliteConnectOptions::new().filename(path))
        .await
        .unwrap()
}

async fn setup() -> (tempfile::TempDir, Store, SqlitePool) {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("a.db");
    let store = Store::open(&p).await.unwrap();
    let pool = raw(&p).await;
    (dir, store, pool)
}

async fn tenant(store: &Store, n: &str) -> TenantStore {
    let id = store.operator().create_tenant(n, "o").await.unwrap().id;
    store.tenant(id)
}

fn run(agent: AgentKey, trigger: TriggerKind) -> NewRun {
    NewRun {
        run_id: RunId::new(),
        agent_key: agent,
        conversation_id: None,
        channel_kind: Some("line".into()),
        trigger,
        schedule_id: None,
        trace_path: None,
    }
}

fn usage(agent: AgentKey, r: RunId, cost: u64) -> UsageRecord {
    UsageRecord {
        agent_key: agent,
        conversation_id: None,
        run_id: r,
        provider: "p".into(),
        model: "m".into(),
        input_tokens: 7,
        output_tokens: 3,
        cache_creation_tokens: 0,
        cache_read_tokens: 0,
        cost_micros: cost,
    }
}

async fn set_started(pool: &SqlitePool, r: RunId, at: &str) {
    sqlx::query("UPDATE runs SET started_at = ? WHERE run_id = ?")
        .bind(at)
        .bind(r.to_string())
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn normal_run_record_three_calls_reply() {
    let (_d, store, _p) = setup().await;
    let ts = tenant(&store, "A").await;
    let a = ts.create_agent(def("x")).await.unwrap().key;
    let r = run(a, TriggerKind::Message);
    ts.start_agent_run(&r).await.unwrap();
    ts.finish_agent_run(r.run_id, RunResultKind::Reply, 3)
        .await
        .unwrap();
    let rec = store
        .operator()
        .get_run(&r.run_id.to_string())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rec.channel_kind.as_deref(), Some("line"));
    assert_eq!(rec.trigger, TriggerKind::Message);
    assert_eq!(rec.result, RunResultKind::Reply);
    assert_eq!(rec.model_calls, 3);
    assert!(rec.ended_at.unwrap() >= rec.started_at);
}

#[tokio::test]
async fn quota_exhausted_zero_calls_has_record() {
    let (_d, store, _p) = setup().await;
    let ts = tenant(&store, "A").await;
    let a = ts.create_agent(def("x")).await.unwrap().key;
    let r = run(a, TriggerKind::Message);
    ts.start_agent_run(&r).await.unwrap();
    ts.finish_agent_run(r.run_id, RunResultKind::QuotaExhausted, 0)
        .await
        .unwrap();
    let rec = store
        .operator()
        .get_run(&r.run_id.to_string())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rec.result, RunResultKind::QuotaExhausted);
    assert_eq!(rec.model_calls, 0);
}

#[tokio::test]
async fn scheduled_run_points_to_schedule() {
    let (_d, store, _p) = setup().await;
    let ts = tenant(&store, "A").await;
    let a = ts.create_agent(def("x")).await.unwrap().key;
    let mut r = run(a, TriggerKind::Schedule);
    let sid = ScheduleId(RunId::new().0);
    r.schedule_id = Some(sid);
    ts.start_agent_run(&r).await.unwrap();
    let rec = store
        .operator()
        .get_run(&r.run_id.to_string())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rec.trigger, TriggerKind::Schedule);
    assert_eq!(rec.schedule_id, Some(sid));
}

#[tokio::test]
async fn runs_table_has_no_content_columns() {
    let (_d, _s, pool) = setup().await;
    let rows = sqlx::query("SELECT name FROM pragma_table_info('runs')")
        .fetch_all(&pool)
        .await
        .unwrap();
    let names: Vec<String> = rows.iter().map(|r| r.get::<String, _>(0)).collect();
    assert!(!names.is_empty());
    for n in &names {
        for bad in [
            "message", "reply", "text", "content", "prompt", "body", "output",
        ] {
            assert!(!n.contains(bad), "suspicious column {n}");
        }
    }
}

#[tokio::test]
async fn running_run_becomes_interrupted_on_restart() {
    let (_d, store, _p) = setup().await;
    let ts = tenant(&store, "A").await;
    let a = ts.create_agent(def("x")).await.unwrap().key;
    let r = run(a, TriggerKind::Message);
    ts.start_agent_run(&r).await.unwrap();
    store.operator().mark_interrupted_runs().await.unwrap();
    let rec = store
        .operator()
        .get_run(&r.run_id.to_string())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rec.result, RunResultKind::Interrupted);
    assert!(rec.ended_at.is_some());
}

#[tokio::test]
async fn runs_survive_agent_and_tenant_deletion() {
    let (_d, store, _p) = setup().await;
    let ts = tenant(&store, "A").await;
    let a = ts.create_agent(def("x")).await.unwrap().key;
    let r = run(a, TriggerKind::Message);
    ts.start_agent_run(&r).await.unwrap();
    ts.record_usage(&usage(a, r.run_id, 5)).await.unwrap();
    ts.delete_agent(a).await.unwrap();
    let op = store.operator();
    let rec = op.get_run(&r.run_id.to_string()).await.unwrap().unwrap();
    assert_eq!(rec.agent_slug.as_ref().unwrap().as_str(), "x");
    ts.delete_tenant().await.unwrap();
    assert!(op.get_run(&r.run_id.to_string()).await.unwrap().is_some());
    assert_eq!(op.run_usage(&r.run_id.to_string()).await.unwrap().len(), 1);
}

#[tokio::test]
async fn backfill_two_usage_rows() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("m");
    std::fs::create_dir(&old).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    for e in std::fs::read_dir(&src).unwrap() {
        let e = e.unwrap();
        let n = e.file_name().to_string_lossy().into_owned();
        if n.ends_with(".sql") && n.as_str() < "0028" {
            std::fs::copy(e.path(), old.join(&n)).unwrap();
        }
    }
    let path = dir.path().join("a.db");
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true)
            .foreign_keys(false),
    )
    .await
    .unwrap();
    sqlx::migrate::Migrator::new(old.as_path())
        .await
        .unwrap()
        .run(&pool)
        .await
        .unwrap();
    let t = TenantId::random();
    let a = AgentKey::random();
    for at in ["2026-10-01T10:00:09Z", "2026-10-01T10:00:02Z"] {
        sqlx::query(
            "INSERT INTO model_usage
            (created_at, tenant_id, agent_key, agent_slug, conversation_id, run_id, provider,
             model, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens,
             cost_micros, credential_source, priced, call_kind)
         VALUES (?, ?, ?, 'h', NULL, 'old-run', 'b', 'm', 1, 1, 0, 0, 1, 'platform', 1, 'turn')",
        )
        .bind(at)
        .bind(t.to_string())
        .bind(a.to_string())
        .execute(&pool)
        .await
        .unwrap();
    }
    pool.close().await;
    let store = Store::open(&path).await.unwrap();
    let rec = store.operator().get_run("old-run").await.unwrap().unwrap();
    assert_eq!(rec.model_calls, 2);
    assert_eq!(rec.result, RunResultKind::Unknown);
    assert!(rec.ended_at.is_none());
    assert_eq!(rec.started_at.to_rfc3339(), "2026-10-01T10:00:02+00:00");
}

#[tokio::test]
async fn listing_semantics() {
    let (_d, store, pool) = setup().await;
    let a = tenant(&store, "A").await;
    let b = tenant(&store, "B").await;
    let w = a.create_agent(def("w")).await.unwrap().key;
    let r2 = a.create_agent(def("r")).await.unwrap().key;
    let bw = b.create_agent(def("w")).await.unwrap().key;

    let plat = run(w, TriggerKind::Message);
    a.start_agent_run(&plat).await.unwrap();
    a.record_usage(&usage(w, plat.run_id, 100)).await.unwrap();
    let own = run(r2, TriggerKind::Message);
    a.start_agent_run(&own).await.unwrap();
    a.record_usage_with(
        &usage(r2, own.run_id, 50),
        UsageMeta {
            source: CredentialSource::Tenant,
            priced: true,
        },
    )
    .await
    .unwrap();
    let zero = run(w, TriggerKind::Message);
    a.start_agent_run(&zero).await.unwrap();
    a.finish_agent_run(zero.run_id, RunResultKind::QuotaExhausted, 0)
        .await
        .unwrap();
    let other = run(bw, TriggerKind::Message);
    b.start_agent_run(&other).await.unwrap();
    let before = run(w, TriggerKind::Message);
    a.start_agent_run(&before).await.unwrap();
    let after = run(w, TriggerKind::Message);
    a.start_agent_run(&after).await.unwrap();

    set_started(&pool, plat.run_id, "2026-11-10T00:00:00Z").await;
    set_started(&pool, own.run_id, "2026-11-20T00:00:00Z").await;
    set_started(&pool, zero.run_id, "2026-11-01T00:00:00Z").await;
    set_started(&pool, other.run_id, "2026-11-05T00:00:00Z").await;
    set_started(&pool, before.run_id, "2026-10-31T23:59:59Z").await;
    set_started(&pool, after.run_id, "2026-12-01T00:00:00Z").await;

    let nov = Utc.with_ymd_and_hms(2026, 11, 15, 0, 0, 0).unwrap();
    let p = a.runs_with_usage(nov, None, 1).await.unwrap();
    let ids: Vec<_> = p.runs.iter().map(|r| r.run.run_id.clone()).collect();
    assert_eq!(
        ids,
        [own.run_id, plat.run_id, zero.run_id].map(|r| r.to_string())
    );
    assert!(!p.runs[0].usage.has_platform_usage);
    assert_eq!(p.runs[0].usage.platform_cost_micros, 0);
    assert_eq!(p.runs[0].usage.input_tokens, 7);
    assert_eq!(p.runs[1].usage.platform_cost_micros, 100);
    assert_eq!(p.runs[2].usage.usage_calls, 0);
    assert_eq!(p.runs[2].usage.input_tokens, 0);

    let f = a.runs_with_usage(nov, Some(r2), 1).await.unwrap();
    assert_eq!(f.runs.len(), 1);
    assert_eq!(f.runs[0].run.run_id, own.run_id.to_string());
}

#[tokio::test]
async fn listing_pages_of_fifty_newest_first() {
    let (_d, store, pool) = setup().await;
    let a = tenant(&store, "A").await;
    let w = a.create_agent(def("w")).await.unwrap().key;
    for i in 0..120u32 {
        let r = run(w, TriggerKind::Message);
        a.start_agent_run(&r).await.unwrap();
        set_started(
            &pool,
            r.run_id,
            &format!("2026-11-{:02}T{:02}:{:02}:00Z", 1 + i / 24, i % 24, i % 60),
        )
        .await;
    }
    let nov = Utc.with_ymd_and_hms(2026, 11, 15, 0, 0, 0).unwrap();
    let p1 = a.runs_with_usage(nov, None, 1).await.unwrap();
    let p2 = a.runs_with_usage(nov, None, 2).await.unwrap();
    let p3 = a.runs_with_usage(nov, None, 3).await.unwrap();
    assert_eq!(p1.total, 120);
    assert_eq!(p1.runs.len(), 50);
    assert_eq!(p2.runs.len(), 50);
    assert_eq!(p3.runs.len(), 20);
    let times: Vec<_> = p1
        .runs
        .iter()
        .chain(&p2.runs)
        .chain(&p3.runs)
        .map(|r| r.run.started_at)
        .collect();
    assert!(times.windows(2).all(|w| w[0] >= w[1]));
}
