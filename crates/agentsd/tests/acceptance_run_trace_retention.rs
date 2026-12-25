//! Blind acceptance tests of trace retention (追蹤的保留期限) and of
//! `agentsd run show` for expired and unknown runs (營運者依 run id 查詢執行).

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::time::Duration;

use agents_agent_loop::RunTrace;
use agents_agent_loop::trace::{
    RunEndEvent, RunStartEvent, TraceEvent, TraceLimits, trace_relative_path,
};
use agents_core::{AgentKey, RunId, TenantId};
use agents_scheduler::ManualClock;
use agents_store::{
    CallKind, CredentialSource, NewRun, RunResultKind, Store, TriggerKind, UsageMeta, UsageRecord,
};
use agentsd::sweep::{TracePruneSettings, run_trace_prune};
use chrono::{DateTime, Utc};
use serde_json::Value;

struct Env {
    dir: tempfile::TempDir,
    config: PathBuf,
    store: Store,
    tenant: TenantId,
    agent: AgentKey,
}

impl Env {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let config = dir.path().join("agents.toml");
        std::fs::write(
            &config,
            "data_dir = \"data\"\n[trace]\nretention_days = 90\n",
        )
        .unwrap();
        let store = Store::open(data.join("agents.db")).await.unwrap();
        let tenant = store
            .operator()
            .create_tenant("Retention Co", "owner")
            .await
            .unwrap()
            .id;
        Self {
            dir,
            config,
            store,
            tenant,
            agent: AgentKey::random(),
        }
    }

    fn data(&self) -> PathBuf {
        self.dir.path().join("data")
    }

    /// A finished run that started at `started_at`, with a trace file, one
    /// usage row and its record's start time moved to `started_at`.
    async fn run_started_at(&self, started_at: DateTime<Utc>) -> (RunId, PathBuf) {
        let run_id = RunId::new();
        let rel = trace_relative_path(
            &self.tenant.to_string(),
            &self.agent.to_string(),
            started_at,
            &run_id.to_string(),
        );
        let store = self.store.tenant(self.tenant);
        store
            .start_agent_run(&NewRun {
                run_id,
                agent_key: self.agent,
                conversation_id: None,
                channel_kind: Some("line".into()),
                trigger: TriggerKind::Message,
                schedule_id: None,
                trace_path: Some(rel.display().to_string()),
            })
            .await
            .unwrap();
        store
            .finish_agent_run(run_id, RunResultKind::Reply, 1)
            .await
            .unwrap();
        store
            .record_usage_kind(
                &UsageRecord {
                    agent_key: self.agent,
                    conversation_id: None,
                    run_id,
                    provider: "anthropic".into(),
                    model: "claude-opus-5-5".into(),
                    input_tokens: 1000,
                    output_tokens: 50,
                    cache_creation_tokens: 0,
                    cache_read_tokens: 0,
                    cost_micros: 4_000,
                },
                UsageMeta {
                    source: CredentialSource::Platform,
                    priced: true,
                },
                CallKind::Turn,
            )
            .await
            .unwrap();
        // Age the record (there is no API for a past start time).
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new().filename(self.data().join("agents.db")),
            )
            .await
            .unwrap();
        let fmt: String = sqlx::query_scalar("SELECT started_at FROM runs WHERE run_id = ?")
            .bind(run_id.to_string())
            .fetch_one(&pool)
            .await
            .unwrap();
        // Keep the stored text format: replace the date-time prefix.
        let aged = format!("{}{}", started_at.format("%Y-%m-%dT%H:%M:%S"), &fmt[19..]);
        let aged = if fmt.as_bytes()[10] == b' ' {
            aged.replacen('T', " ", 1)
        } else {
            aged
        };
        sqlx::query("UPDATE runs SET started_at = ?, ended_at = ? WHERE run_id = ?")
            .bind(&aged)
            .bind(&aged)
            .bind(run_id.to_string())
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;

        let path = self.data().join(&rel);
        let trace = RunTrace::new(&path);
        trace.event(TraceEvent::RunStart(RunStartEvent {
            ts: started_at,
            run_id: run_id.to_string(),
            tenant: self.tenant.to_string(),
            agent_key: self.agent.to_string(),
            agent_slug: Some("assistant".into()),
            channel_kind: Some("line".into()),
            trigger: "message".into(),
            schedule_id: None,
            model: "claude-opus-5-5".into(),
            provider: "anthropic".into(),
            source: "platform".into(),
            effort: None,
            limits: TraceLimits {
                max_model_calls: 10,
                max_tokens: 1000,
                timeout_s: 60,
            },
        }));
        trace.event(TraceEvent::RunEnd(RunEndEvent {
            ts: started_at,
            result: "reply".into(),
            model_calls: 1,
            ms: 10,
        }));
        assert!(path.exists());
        (run_id, path)
    }

    fn cli(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_agentsd"))
            .arg("--config")
            .arg(&self.config)
            .args(args)
            .env_remove("AGENTS_CONFIG")
            .env("NO_COLOR", "1")
            .output()
            .unwrap()
    }

    fn show_json(&self, run_id: RunId) -> Value {
        let out = self.cli(&["run", "show", &run_id.to_string(), "--json"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

fn day_dir(trace: &Path) -> PathBuf {
    trace.parent().unwrap().to_path_buf()
}

/// Scenario 過期刪除 + 追蹤已過期: with a 90-day retention, a 91-day-old
/// trace is deleted by the periodic prune, an 89-day-old one stays; the
/// records and usage stay; `run show` says the trace expired and still
/// shows the record and usage.
#[tokio::test]
async fn expired_traces_are_pruned_and_run_show_says_so() {
    let env = Env::new().await;
    let now = Utc::now();
    let (old_run, old_trace) = env.run_started_at(now - chrono::Days::new(91)).await;
    let (recent_run, recent_trace) = env.run_started_at(now - chrono::Days::new(89)).await;
    let (today_run, today_trace) = env.run_started_at(now).await;

    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let prune = tokio::spawn(run_trace_prune(
        env.data(),
        Arc::new(ManualClock::new(now)),
        TracePruneSettings {
            first_after: Duration::ZERO,
            interval: Duration::from_secs(3600),
            retention_days: 90,
        },
        async {
            let _ = stop_rx.await;
        },
    ));
    for _ in 0..400 {
        if !day_dir(&old_trace).exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    stop_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), prune)
        .await
        .expect("the prune stops")
        .unwrap();

    assert!(!old_trace.exists(), "91-day-old trace deleted");
    assert!(!day_dir(&old_trace).exists(), "its date directory too");
    assert!(recent_trace.exists(), "89-day-old trace kept");
    assert!(today_trace.exists(), "today's trace kept");

    let op = env.store.operator();
    for run in [old_run, recent_run, today_run] {
        let id = run.to_string();
        assert!(op.get_run(&id).await.unwrap().is_some(), "record kept");
        assert_eq!(op.run_usage(&id).await.unwrap().len(), 1, "usage kept");
    }

    let doc = env.show_json(old_run);
    assert_eq!(doc["trace_status"], "expired");
    assert!(doc["trace"].is_null());
    assert_eq!(doc["run"]["run_id"], old_run.to_string());
    assert_eq!(doc["usage"].as_array().unwrap().len(), 1);

    let doc = env.show_json(recent_run);
    assert_eq!(doc["trace_status"], "ok");
    assert_eq!(doc["trace"].as_array().unwrap().len(), 2);

    let out = env.cli(&["run", "show", &old_run.to_string()]);
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout).to_lowercase();
    assert!(
        text.contains("expired") || text.contains("retention"),
        "explains the expiry: {text}"
    );
    assert!(text.contains("reply"), "still shows the record: {text}");
    assert!(
        text.contains("cost") && text.contains("0.004"),
        "still shows the usage cost: {text}"
    );
}

/// The prune judges by the date directory name, not by file times, and
/// keeps traces of other agents and tenants within the retention.
#[test]
fn prune_uses_directory_dates_only() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("runs");
    let today = Utc::now().date_naive();
    let mk = |tenant: &str, agent: &str, date: chrono::NaiveDate| {
        let d = root
            .join(tenant)
            .join(agent)
            .join(date.format("%Y-%m-%d").to_string());
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("r.jsonl"), b"{}\n").unwrap();
        d
    };
    let old = mk("t1", "a1", today - chrono::Days::new(120));
    let keep = mk("t1", "a1", today - chrono::Days::new(10));
    let other = mk("t2", "a9", today);
    let before = today - chrono::Days::new(90);
    let n = agentsd::sweep::prune_trace_dirs(&root, before).unwrap();
    assert_eq!(n, 1);
    assert!(!old.exists());
    assert!(keep.exists());
    assert!(other.exists());
}

/// Scenario 不存在的 run id: a run id with no record and no usage fails
/// with a message, as text and as JSON.
#[tokio::test]
async fn unknown_run_id_fails() {
    let env = Env::new().await;
    let unknown = RunId::new().to_string();
    for json in [false, true] {
        let mut args = vec!["run", "show", unknown.as_str()];
        if json {
            args.push("--json");
        }
        let out = env.cli(&args);
        assert!(!out.status.success(), "json={json}: must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(&unknown) || stderr.to_lowercase().contains("no run"),
            "says the run was not found: {stderr}"
        );
    }
}
