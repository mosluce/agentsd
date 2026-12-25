//! run-cost-trace 4.6: `agentsd run show <run_id> [--json]` prints a run's
//! record, its trace timeline and its usage totals from `model_usage`, with
//! a `trace_status` of ok / expired / missing / disabled, and fails for an
//! unknown run id.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use agents_agent_loop::RunTrace;
use agents_agent_loop::trace::{
    CompactionEvent, CompactionSkippedEvent, ModelCallEvent, RequestSizes, RunEndEvent,
    RunStartEvent, ToolEvent, TraceEvent, TraceLimits, TraceUsage, trace_relative_path,
};
use agents_core::{AgentKey, RunId, TenantId};
use agents_store::{
    CallKind, CredentialSource, NewRun, RunResultKind, Store, TriggerKind, UsageMeta, UsageRecord,
};
use chrono::Utc;
use serde_json::Value;

fn agentsd(config: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentsd"));
    cmd.arg("--config").arg(config).args(args);
    cmd.env_remove("AGENTS_CONFIG").env("NO_COLOR", "1");
    cmd.output().unwrap()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

struct Fixture {
    dir: tempfile::TempDir,
    config: PathBuf,
    store: Store,
    tenant: TenantId,
    agent: AgentKey,
}

impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("agents.toml");
        std::fs::write(&config, "data_dir = \"data\"\n").unwrap();
        std::fs::create_dir_all(dir.path().join("data")).unwrap();
        let store = Store::open(dir.path().join("data").join("agents.db"))
            .await
            .unwrap();
        let tenant = store
            .operator()
            .create_tenant("Acme", "owner")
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

    /// Starts and finishes a run; `trace` decides whether it has a trace
    /// path (the file is not written here).
    async fn run(&self, trace: bool) -> (RunId, Option<PathBuf>) {
        let run_id = RunId::new();
        let rel = trace.then(|| {
            trace_relative_path(
                &self.tenant.to_string(),
                &self.agent.to_string(),
                Utc::now(),
                &run_id.to_string(),
            )
        });
        let store = self.store.tenant(self.tenant);
        store
            .start_agent_run(&NewRun {
                run_id,
                agent_key: self.agent,
                conversation_id: None,
                channel_kind: Some("line".into()),
                trigger: TriggerKind::Message,
                schedule_id: None,
                trace_path: rel.as_ref().map(|r| r.display().to_string()),
            })
            .await
            .unwrap();
        store
            .finish_agent_run(run_id, RunResultKind::Reply, 2)
            .await
            .unwrap();
        (run_id, rel.map(|r| self.data().join(r)))
    }

    async fn usage(&self, run_id: RunId, source: CredentialSource, kind: CallKind, cost: u64) {
        self.store
            .tenant(self.tenant)
            .record_usage_kind(
                &UsageRecord {
                    agent_key: self.agent,
                    conversation_id: None,
                    run_id,
                    provider: "anthropic".into(),
                    model: "claude-opus-5-5".into(),
                    input_tokens: 1000,
                    output_tokens: 100,
                    cache_creation_tokens: 10,
                    cache_read_tokens: 500,
                    cost_micros: cost,
                },
                UsageMeta {
                    source,
                    priced: true,
                },
                kind,
            )
            .await
            .unwrap();
    }

    fn show(&self, run_id: &str, json: bool) -> Output {
        let mut args = vec!["run", "show", run_id];
        if json {
            args.push("--json");
        }
        agentsd(&self.config, &args)
    }

    fn show_json(&self, run_id: RunId) -> Value {
        let out = self.show(&run_id.to_string(), true);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

fn write_trace(path: &Path, run_id: RunId) {
    let trace = RunTrace::new(path);
    let ts = Utc::now();
    trace.event(TraceEvent::RunStart(RunStartEvent {
        ts,
        run_id: run_id.to_string(),
        tenant: "t".into(),
        agent_key: "a".into(),
        agent_slug: Some("helper".into()),
        channel_kind: Some("line".into()),
        trigger: "message".into(),
        schedule_id: None,
        model: "claude-opus-5-5".into(),
        provider: "anthropic".into(),
        source: "platform".into(),
        effort: Some("medium".into()),
        limits: TraceLimits {
            max_model_calls: 50,
            max_tokens: 16000,
            timeout_s: 600,
        },
    }));
    trace.event(TraceEvent::ModelCall(ModelCallEvent {
        n: 1,
        ts,
        ms: 1200,
        request: RequestSizes {
            system_bytes: 4321,
            tools_count: 7,
            tools_bytes: 9000,
            history_messages: 14,
            history_bytes: 20000,
            images: 1,
            ..RequestSizes::default()
        },
        attempts: vec![TraceUsage {
            input: 1000,
            output: 100,
            cache_write: 10,
            cache_read: 500,
        }],
        retries: 0,
        stop_reason: Some("tool_use".into()),
        error_kind: None,
        applied_edits: vec![],
        context_editing_retry: false,
    }));
    trace.event(TraceEvent::Tool(ToolEvent {
        n: 1,
        name: "bash".into(),
        category: "command".into(),
        ms: 532,
        ok: true,
        input_excerpt: "{\"command\":\"ls -la\"}".into(),
        result_bytes: 15360,
        truncated: false,
    }));
    trace.event(TraceEvent::RunEnd(RunEndEvent {
        ts,
        result: "reply".into(),
        model_calls: 2,
        ms: 3000,
    }));
}

#[tokio::test]
async fn show_prints_timeline_and_usage_totals() {
    let f = Fixture::new().await;
    let (run_id, path) = f.run(true).await;
    write_trace(path.as_deref().unwrap(), run_id);
    f.usage(run_id, CredentialSource::Platform, CallKind::Turn, 12_000)
        .await;
    f.usage(run_id, CredentialSource::Platform, CallKind::Turn, 8_000)
        .await;
    f.usage(
        run_id,
        CredentialSource::Platform,
        CallKind::Compaction,
        1_500,
    )
    .await;

    let out = f.show(&run_id.to_string(), false);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = stdout(&out);
    assert!(text.contains(&format!("run {run_id}")), "{text}");
    assert!(text.contains("line / message"), "{text}");
    assert!(text.contains("result    reply, 2 model calls"), "{text}");
    assert!(text.contains("trace     ok"), "{text}");
    let start = text.find("run_start").unwrap();
    let call = text.find("model_call  #1").unwrap();
    let tool = text.find("tool #1 bash (command)").unwrap();
    let end = text.find("run_end").unwrap();
    assert!(start < call && call < tool && tool < end, "{text}");
    assert!(text.contains("system=4321B tools=7/9000B"), "{text}");
    assert!(text.contains("history=14 msgs/20000B"), "{text}");
    assert!(text.contains("result=15360B"), "{text}");
    // Totals from model_usage, per call kind, with the platform cost.
    assert!(text.contains("turn        platform"), "{text}");
    assert!(text.contains("compaction  platform"), "{text}");
    assert!(text.contains("0.020000"), "{text}");
    assert!(text.contains("platform cost: 0.021500 USD"), "{text}");
}

/// idle-warm-compaction 3.3: `compaction` events show what triggered
/// them (`threshold` or `idle`), in the text and JSON forms.
#[tokio::test]
async fn show_prints_the_compaction_trigger() {
    let f = Fixture::new().await;
    let (run_id, path) = f.run(true).await;
    let path = path.unwrap();
    write_trace(&path, run_id);
    let trace = RunTrace::new(&path);
    // compaction-summary-size D3: the threshold event has the summary size
    // and estimate; the idle one is a line written before those fields.
    for (trigger, fallback, size) in [
        ("threshold", false, Some((2_800, 24_000))),
        ("idle", true, None),
    ] {
        trace.event(TraceEvent::Compaction(CompactionEvent {
            ts: Utc::now(),
            ms: 800,
            model: "claude-opus-5-5".into(),
            attempts: vec![TraceUsage {
                input: 20,
                output: 900,
                cache_write: 400,
                cache_read: 60_000,
            }],
            ok: true,
            fallback,
            trigger: trigger.into(),
            summary_chars: size.map(|(c, _)| c),
            summarized_tokens_est: size.map(|(_, e)| e),
        }));
    }
    trace.event(TraceEvent::CompactionSkipped(CompactionSkippedEvent {
        ts: Utc::now(),
        trigger: "idle".into(),
        summarized_tokens_est: 3_000,
        min_summarized_tokens: 10_000,
        reason: "too_little_to_summarize".into(),
    }));
    drop(trace);
    f.usage(
        run_id,
        CredentialSource::Platform,
        CallKind::Compaction,
        1_500,
    )
    .await;

    let text = stdout(&f.show(&run_id.to_string(), false));
    let threshold = text
        .find("compaction  trigger=threshold model=claude-opus-5-5")
        .unwrap_or_else(|| panic!("{text}"));
    let idle = text
        .find("compaction  trigger=idle model=claude-opus-5-5")
        .unwrap_or_else(|| panic!("{text}"));
    assert!(
        text.find("run_end").unwrap() < threshold && threshold < idle,
        "{text}"
    );
    assert!(
        text.contains("summary=2800 chars est=24000 tokens"),
        "{text}"
    );
    assert!(text.contains("summary=? chars est=? tokens"), "{text}");
    let skipped = text
        .find("compaction  trigger=idle skipped: too_little_to_summarize (est=3000 < min=10000 tokens)")
        .unwrap_or_else(|| panic!("{text}"));
    assert!(idle < skipped, "{text}");

    let v = f.show_json(run_id);
    let triggers: Vec<_> = v["trace"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["ev"] == "compaction")
        .map(|e| e["trigger"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(triggers, ["threshold", "idle"]);
    let trace = v["trace"].as_array().unwrap();
    let first = trace.iter().find(|e| e["ev"] == "compaction").unwrap();
    assert_eq!(first["summary_chars"], 2_800);
    assert_eq!(first["summarized_tokens_est"], 24_000);
    let skip = trace
        .iter()
        .find(|e| e["ev"] == "compaction_skipped")
        .unwrap_or_else(|| panic!("{v}"));
    assert_eq!(skip["summarized_tokens_est"], 3_000);
    assert_eq!(skip["min_summarized_tokens"], 10_000);
}

#[tokio::test]
async fn show_json_has_run_usage_trace_and_status() {
    let f = Fixture::new().await;
    let (run_id, path) = f.run(true).await;
    write_trace(path.as_deref().unwrap(), run_id);
    f.usage(run_id, CredentialSource::Platform, CallKind::Turn, 12_000)
        .await;
    f.usage(run_id, CredentialSource::Tenant, CallKind::Turn, 9_999)
        .await;

    let v = f.show_json(run_id);
    assert_eq!(v["trace_status"], "ok");
    assert_eq!(v["run"]["run_id"], run_id.to_string());
    assert_eq!(v["run"]["tenant_id"], f.tenant.to_string());
    assert_eq!(v["run"]["trigger"], "message");
    assert_eq!(v["run"]["channel_kind"], "line");
    assert_eq!(v["run"]["result"], "reply");
    assert_eq!(v["run"]["model_calls"], 2);
    let usage = v["usage"].as_array().unwrap();
    assert_eq!(usage.len(), 2);
    assert_eq!(usage[0]["credential_source"], "platform");
    assert_eq!(usage[0]["call_kind"], "turn");
    assert_eq!(usage[0]["cost_micros"], 12_000);
    assert_eq!(usage[1]["credential_source"], "tenant");
    let trace = v["trace"].as_array().unwrap();
    let evs: Vec<_> = trace.iter().map(|e| e["ev"].as_str().unwrap()).collect();
    assert_eq!(evs, ["run_start", "model_call", "tool", "run_end"]);
    assert!(trace.iter().all(|e| e["v"] == 1));

    // The text form keeps the tenant key's calls apart, without a cost.
    let text = stdout(&f.show(&run_id.to_string(), false));
    assert!(text.contains("turn        tenant"), "{text}");
    assert!(text.contains("platform cost: 0.012000 USD"), "{text}");
}

#[tokio::test]
async fn trace_status_missing_disabled_and_expired() {
    let f = Fixture::new().await;
    // A trace path whose file does not exist, within the retention.
    let (missing, _) = f.run(true).await;
    // No trace path at all.
    let (disabled, _) = f.run(false).await;
    // A trace path whose run started long before the retention.
    let (expired, _) = f.run(true).await;
    let pool = sqlx::SqlitePool::connect(&format!(
        "sqlite://{}",
        f.data().join("agents.db").display()
    ))
    .await
    .unwrap();
    sqlx::query("UPDATE runs SET started_at = ? WHERE run_id = ?")
        .bind(Utc::now() - chrono::Duration::days(120))
        .bind(expired.to_string())
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    for (run_id, status) in [
        (missing, "missing"),
        (disabled, "disabled"),
        (expired, "expired"),
    ] {
        let v = f.show_json(run_id);
        assert_eq!(v["trace_status"], status, "{run_id}");
        assert!(v["trace"].is_null());
        assert_eq!(v["run"]["result"], "reply");
        assert_eq!(v["usage"].as_array().unwrap().len(), 0);
        let text = stdout(&f.show(&run_id.to_string(), false));
        assert!(text.contains(&format!("trace     {status}")), "{text}");
        assert!(text.contains("no model calls were recorded"), "{text}");
    }
    let text = stdout(&f.show(&expired.to_string(), false));
    assert!(text.contains("90-day retention"), "{text}");
}

#[tokio::test]
async fn usage_without_a_run_record_is_still_shown() {
    let f = Fixture::new().await;
    let run_id = RunId::new();
    f.usage(run_id, CredentialSource::Platform, CallKind::Turn, 700)
        .await;
    let v = f.show_json(run_id);
    assert!(v["run"].is_null());
    assert_eq!(v["trace_status"], "disabled");
    assert_eq!(v["usage"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn unknown_run_id_fails() {
    let f = Fixture::new().await;
    f.run(false).await;
    let out = f.show(&RunId::new().to_string(), false);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("no run"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = f.show("not-a-run", true);
    assert!(!out.status.success());
}

#[test]
fn run_show_needs_an_existing_database() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("agents.toml");
    std::fs::write(&config, "data_dir = \"data\"\n").unwrap();
    let out = agentsd(&config, &["run", "show", "x"]);
    assert!(!out.status.success());
    assert!(!dir.path().join("data").join("agents.db").exists());
}
