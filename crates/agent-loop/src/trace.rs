//! Per-run trace files (run-cost-trace D3, D4).
//!
//! A [`RunTrace`] appends one JSON object per line (`{"v": 1, "ev": ...}`)
//! to `<data_dir>/runs/<tenant>/<agent_key>/<YYYY-MM-DD>/<run_id>.jsonl`.
//! Events carry sizes, counts, token usage, timings and identifiers only:
//! never prompt, message, reply, summary or tool output text. The one
//! exception is a tool's [`input_excerpt`] (at most
//! [`INPUT_EXCERPT_CHARS`] characters of its serialized arguments).
//!
//! Tracing never affects a run: the file is created on the first event,
//! and any I/O error is logged once with `warn!`, after which the trace
//! drops every further event.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use agents_core::tool::ToolCategory;
use agents_model::{AppliedEdit, MessagesRequest, ProviderError, Usage};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Version of the trace line format (`v`).
pub const TRACE_FORMAT_VERSION: u32 = 1;

/// Directory under `data_dir` that holds all trace files.
pub const TRACE_DIR: &str = "runs";

/// Longest [`input_excerpt`], in characters.
pub const INPUT_EXCERPT_CHARS: usize = 200;

/// The trace file of a run, relative to `data_dir`:
/// `runs/<tenant>/<agent_key>/<YYYY-MM-DD>/<run_id>.jsonl`, dated by the
/// run's UTC start (D1).
pub fn trace_relative_path(
    tenant: &str,
    agent_key: &str,
    started_at: DateTime<Utc>,
    run_id: &str,
) -> PathBuf {
    Path::new(TRACE_DIR)
        .join(tenant)
        .join(agent_key)
        .join(started_at.format("%Y-%m-%d").to_string())
        .join(format!("{run_id}.jsonl"))
}

/// One trace line: the format version and the event, flattened.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TraceLine {
    pub v: u32,
    #[serde(flatten)]
    pub event: TraceEvent,
}

/// A trace event (D4), tagged by `ev`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "ev", rename_all = "snake_case")]
pub enum TraceEvent {
    RunStart(RunStartEvent),
    ModelCall(ModelCallEvent),
    Tool(ToolEvent),
    QuotaStop(QuotaStopEvent),
    RunEnd(RunEndEvent),
    Compaction(CompactionEvent),
    /// A compaction that was not started because too little was new to
    /// summarize (compaction-summary-size D3).
    CompactionSkipped(CompactionSkippedEvent),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunStartEvent {
    pub ts: DateTime<Utc>,
    pub run_id: String,
    pub tenant: String,
    pub agent_key: String,
    pub agent_slug: Option<String>,
    pub channel_kind: Option<String>,
    /// `message`, `schedule` or `unknown`.
    pub trigger: String,
    pub schedule_id: Option<String>,
    pub model: String,
    pub provider: String,
    /// Credential source: `platform` or `tenant`.
    pub source: String,
    pub effort: Option<String>,
    pub limits: TraceLimits,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceLimits {
    pub max_model_calls: u32,
    pub max_tokens: u32,
    pub timeout_s: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelCallEvent {
    /// 1-based model call number within the run.
    pub n: u32,
    pub ts: DateTime<Utc>,
    pub ms: u64,
    pub request: RequestSizes,
    /// Usage reported by each attempt, retried ones first.
    pub attempts: Vec<TraceUsage>,
    pub retries: u32,
    pub stop_reason: Option<String>,
    /// [`provider_error_kind`] of a failed call; never the error message.
    pub error_kind: Option<String>,
    pub applied_edits: Vec<TraceEdit>,
    /// The call was retried without context editing after the provider
    /// rejected it.
    pub context_editing_retry: bool,
}

/// Sizes of the parts of one model request, in serialized JSON bytes
/// (D4). See [`RequestSizes::measure`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestSizes {
    pub system_bytes: u64,
    pub tools_count: u64,
    pub tools_bytes: u64,
    pub summary_bytes: u64,
    pub history_messages: u64,
    pub history_bytes: u64,
    pub tool_result_bytes: u64,
    pub images: u64,
    pub context_editing: bool,
}

/// Token usage of one attempt.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceUsage {
    pub input: u64,
    pub output: u64,
    pub cache_write: u64,
    pub cache_read: u64,
}

impl From<&Usage> for TraceUsage {
    fn from(u: &Usage) -> Self {
        Self {
            input: u.input_tokens,
            output: u.output_tokens,
            cache_write: u.cache_creation_input_tokens,
            cache_read: u.cache_read_input_tokens,
        }
    }
}

/// One context edit the provider applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceEdit {
    pub kind: String,
    pub cleared: u64,
    pub cleared_input_tokens: u64,
}

impl From<&AppliedEdit> for TraceEdit {
    fn from(e: &AppliedEdit) -> Self {
        Self {
            kind: e.kind.clone(),
            cleared: e.cleared_count,
            cleared_input_tokens: e.cleared_input_tokens,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolEvent {
    /// The model call whose response requested the tool.
    pub n: u32,
    pub name: String,
    pub category: String,
    pub ms: u64,
    pub ok: bool,
    /// See [`input_excerpt`].
    pub input_excerpt: String,
    pub result_bytes: u64,
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaStopEvent {
    pub after_model_calls: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunEndEvent {
    pub ts: DateTime<Utc>,
    /// Stable result string (`agents_store::RunResultKind::as_str`).
    pub result: String,
    pub model_calls: u32,
    pub ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactionEvent {
    pub ts: DateTime<Utc>,
    pub ms: u64,
    pub model: String,
    pub attempts: Vec<TraceUsage>,
    pub ok: bool,
    /// The summary fell back to the run's model.
    pub fallback: bool,
    /// What started the compaction: `threshold` or `idle`
    /// (idle-warm-compaction D6). Lines written before the field existed
    /// read as `threshold`, the only trigger there was.
    #[serde(default = "threshold_trigger")]
    pub trigger: String,
    /// Characters of the summary the call returned; `None` when it
    /// returned none, and in lines written before the field existed
    /// (compaction-summary-size D3).
    #[serde(default)]
    pub summary_chars: Option<u64>,
    /// Estimated tokens of the messages summarized (compaction-summary-size
    /// D2/D3); `None` in lines written before the field existed.
    #[serde(default)]
    pub summarized_tokens_est: Option<u64>,
}

/// The `reason` of a [`CompactionSkippedEvent`]: the messages to summarize
/// were estimated below `min_summarized_tokens`.
pub const SKIP_TOO_LITTLE: &str = "too_little_to_summarize";

/// A compaction that made no summary call (compaction-summary-size D3).
/// Numbers only, never conversation text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactionSkippedEvent {
    pub ts: DateTime<Utc>,
    /// `threshold` or `idle`.
    pub trigger: String,
    pub summarized_tokens_est: u64,
    pub min_summarized_tokens: u64,
    /// [`SKIP_TOO_LITTLE`].
    pub reason: String,
}

fn threshold_trigger() -> String {
    "threshold".to_owned()
}

/// The variant name of a provider error, without its message (which can
/// carry prompt fragments, D4).
pub fn provider_error_kind(e: &ProviderError) -> &'static str {
    match e {
        ProviderError::Transient { .. } => "Transient",
        ProviderError::Auth(_) => "Auth",
        ProviderError::QuotaExhausted(_) => "QuotaExhausted",
        ProviderError::InvalidRequest(_) => "InvalidRequest",
        ProviderError::ContextTooLong(_) => "ContextTooLong",
        ProviderError::Other(_) => "Other",
    }
}

/// Stable name of a tool category, as written to `tool` events.
pub fn category_str(c: ToolCategory) -> &'static str {
    match c {
        ToolCategory::Command => "command",
        ToolCategory::Files => "files",
        ToolCategory::GoogleDrive => "google_drive",
        ToolCategory::GoogleCalendar => "google_calendar",
        ToolCategory::Github => "github",
        ToolCategory::Schedules => "schedules",
        ToolCategory::Skills => "skills",
        ToolCategory::Images => "images",
        ToolCategory::Other => "other",
    }
}

/// The first [`INPUT_EXCERPT_CHARS`] characters of a tool's arguments
/// serialized as JSON (D4). Cut on a character boundary, so multi-byte
/// text is never split.
pub fn input_excerpt(input: &Value) -> String {
    excerpt(&input.to_string(), INPUT_EXCERPT_CHARS)
}

/// The first `max_chars` characters of `s`.
fn excerpt(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((end, _)) => s[..end].to_owned(),
        None => s.to_owned(),
    }
}

/// Serialized JSON size of `v`, in bytes.
fn json_bytes<T: Serialize + ?Sized>(v: &T) -> u64 {
    serde_json::to_vec(v).map_or(0, |b| b.len() as u64)
}

impl RequestSizes {
    /// Measures `req` (D4). `summary` is the conversation summary text
    /// merged into the request's messages, if any: its serialized size is
    /// reported as `summary_bytes` and left out of `history_bytes`, so the
    /// parts add up to the request without double counting.
    /// `tool_result_bytes` is the total of all `tool_result` blocks in the
    /// messages (part of `history_bytes`); `images` counts `image` blocks,
    /// including those inside tool results.
    pub fn measure(req: &MessagesRequest, summary: Option<&str>) -> Self {
        let messages_bytes = json_bytes(&req.messages);
        // The summary sits inside a JSON string; measure it the same way,
        // without the surrounding quotes.
        let summary_bytes = summary.map_or(0, |s| json_bytes(s).saturating_sub(2));
        let mut tool_result_bytes = 0;
        let mut images = 0;
        for m in &req.messages {
            if let Some(blocks) = m.get("content").and_then(Value::as_array) {
                for b in blocks {
                    match block_type(b) {
                        Some("tool_result") => {
                            tool_result_bytes += json_bytes(b);
                            images += count_images(b.get("content"));
                        }
                        Some("image") => images += 1,
                        _ => {}
                    }
                }
            }
        }
        Self {
            system_bytes: json_bytes(&req.system),
            tools_count: req.tools.len() as u64,
            tools_bytes: json_bytes(&req.tools),
            summary_bytes,
            history_messages: req.messages.len() as u64,
            history_bytes: messages_bytes.saturating_sub(summary_bytes),
            tool_result_bytes,
            images,
            context_editing: req.context_editing.is_some(),
        }
    }
}

fn block_type(b: &Value) -> Option<&str> {
    b.get("type").and_then(Value::as_str)
}

/// `image` blocks in a tool result's `content` (a string or a block list).
fn count_images(content: Option<&Value>) -> u64 {
    content.and_then(Value::as_array).map_or(0, |bs| {
        bs.iter().filter(|b| block_type(b) == Some("image")).count() as u64
    })
}

enum State {
    /// No event written yet; the file does not exist.
    Pending,
    Open(BufWriter<File>),
    /// An I/O error occurred (and was logged); events are dropped.
    Disabled,
}

/// Writer of one run's trace file (D3). Shared as `Arc<RunTrace>` by the
/// runner, the tool loop and the background compaction.
pub struct RunTrace {
    path: PathBuf,
    state: Mutex<State>,
}

impl std::fmt::Debug for RunTrace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunTrace")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl RunTrace {
    /// A trace writing to `path` (absolute). Nothing is created until the
    /// first event.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            state: Mutex::new(State::Pending),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether an I/O error has disabled this trace.
    pub fn is_disabled(&self) -> bool {
        matches!(*self.lock(), State::Disabled)
    }

    /// Appends `event` as one line and flushes it. Never fails: on the
    /// first error it logs a warning and disables the trace.
    pub fn event(&self, event: TraceEvent) {
        let mut state = self.lock();
        if matches!(*state, State::Disabled) {
            return;
        }
        let line = TraceLine {
            v: TRACE_FORMAT_VERSION,
            event,
        };
        let result = serde_json::to_vec(&line)
            .map_err(std::io::Error::other)
            .and_then(|mut bytes| {
                bytes.push(b'\n');
                if matches!(*state, State::Pending) {
                    *state = State::Open(BufWriter::new(self.create()?));
                }
                let State::Open(w) = &mut *state else {
                    unreachable!("the trace file was just opened");
                };
                w.write_all(&bytes)?;
                w.flush()
            });
        if let Err(e) = result {
            tracing::warn!(
                path = %self.path.display(),
                error = %e,
                "cannot write the run trace; dropping its remaining events"
            );
            *state = State::Disabled;
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        // A panic while holding the lock leaves at worst a partial line.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Creates the parent directories (`0700`) and the file (`0600`).
    fn create(&self) -> std::io::Result<File> {
        let mut dirs = std::fs::DirBuilder::new();
        dirs.recursive(true);
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
            dirs.mode(0o700);
            opts.mode(0o600);
        }
        if let Some(parent) = self.path.parent() {
            dirs.create(parent)?;
        }
        opts.open(&self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agents_model::ContextEditing;
    use serde_json::json;
    use std::sync::Arc;

    fn ts() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-11-19T01:02:03Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn sample_events() -> Vec<TraceEvent> {
        vec![
            TraceEvent::RunStart(RunStartEvent {
                ts: ts(),
                run_id: "r1".into(),
                tenant: "t1".into(),
                agent_key: "k1".into(),
                agent_slug: Some("assistant".into()),
                channel_kind: Some("line".into()),
                trigger: "schedule".into(),
                schedule_id: Some("s1".into()),
                model: "claude-opus-5-5".into(),
                provider: "anthropic".into(),
                source: "platform".into(),
                effort: Some("high".into()),
                limits: TraceLimits {
                    max_model_calls: 30,
                    max_tokens: 16000,
                    timeout_s: 600,
                },
            }),
            TraceEvent::ModelCall(ModelCallEvent {
                n: 1,
                ts: ts(),
                ms: 1200,
                request: RequestSizes {
                    system_bytes: 10,
                    tools_count: 2,
                    tools_bytes: 20,
                    summary_bytes: 0,
                    history_messages: 3,
                    history_bytes: 30,
                    tool_result_bytes: 5,
                    images: 1,
                    context_editing: true,
                },
                attempts: vec![TraceUsage {
                    input: 1,
                    output: 2,
                    cache_write: 3,
                    cache_read: 4,
                }],
                retries: 0,
                stop_reason: Some("tool_use".into()),
                error_kind: None,
                applied_edits: vec![TraceEdit {
                    kind: "clear_tool_uses_20250919".into(),
                    cleared: 3,
                    cleared_input_tokens: 8000,
                }],
                context_editing_retry: false,
            }),
            TraceEvent::Tool(ToolEvent {
                n: 1,
                name: "bash".into(),
                category: "command".into(),
                ms: 40,
                ok: true,
                input_excerpt: "{\"command\":\"ls\"}".into(),
                result_bytes: 15000,
                truncated: false,
            }),
            TraceEvent::QuotaStop(QuotaStopEvent {
                after_model_calls: 1,
            }),
            TraceEvent::RunEnd(RunEndEvent {
                ts: ts(),
                result: "reply".into(),
                model_calls: 1,
                ms: 1500,
            }),
            TraceEvent::Compaction(CompactionEvent {
                ts: ts(),
                ms: 900,
                model: "claude-haiku-5".into(),
                attempts: vec![TraceUsage::default()],
                ok: true,
                fallback: true,
                trigger: "idle".into(),
                summary_chars: Some(2_800),
                summarized_tokens_est: Some(24_000),
            }),
            TraceEvent::CompactionSkipped(CompactionSkippedEvent {
                ts: ts(),
                trigger: "threshold".into(),
                summarized_tokens_est: 3_000,
                min_summarized_tokens: 10_000,
                reason: SKIP_TOO_LITTLE.into(),
            }),
        ]
    }

    /// compaction-summary-size D3: the summary length and estimate are
    /// written; a skip is its own event with numbers only; a compaction
    /// line written before these fields still reads, with them unknown.
    #[test]
    fn compaction_size_fields_and_skips() {
        let all = sample_events();
        let done = line(all[all.len() - 2].clone());
        assert_eq!(done["ev"], "compaction");
        assert_eq!(done["summary_chars"], 2_800);
        assert_eq!(done["summarized_tokens_est"], 24_000);
        let skip = line(all[all.len() - 1].clone());
        assert_eq!(skip["ev"], "compaction_skipped");
        assert_eq!(skip["trigger"], "threshold");
        assert_eq!(skip["summarized_tokens_est"], 3_000);
        assert_eq!(skip["min_summarized_tokens"], 10_000);
        assert_eq!(skip["reason"], "too_little_to_summarize");
        let keys: Vec<&String> = skip.as_object().unwrap().keys().collect();
        assert_eq!(keys.len(), 7, "{keys:?}");

        let old = r#"{"v":1,"ev":"compaction","ts":"2026-11-23T08:36:15Z","ms":26300,"model":"m","attempts":[],"ok":true,"fallback":false,"trigger":"idle"}"#;
        let TraceLine {
            event: TraceEvent::Compaction(c),
            ..
        } = serde_json::from_str(old).unwrap()
        else {
            panic!("not a compaction");
        };
        assert_eq!(c.summary_chars, None);
        assert_eq!(c.summarized_tokens_est, None);
    }

    fn line(ev: TraceEvent) -> Value {
        serde_json::to_value(TraceLine { v: 1, event: ev }).unwrap()
    }

    #[test]
    fn events_serialize_flat_with_version_and_tag() {
        let ev = sample_events();
        assert_eq!(
            line(ev[0].clone()),
            json!({
                "v": 1, "ev": "run_start", "ts": "2026-11-19T01:02:03Z",
                "run_id": "r1", "tenant": "t1", "agent_key": "k1",
                "agent_slug": "assistant", "channel_kind": "line",
                "trigger": "schedule", "schedule_id": "s1",
                "model": "claude-opus-5-5", "provider": "anthropic",
                "source": "platform", "effort": "high",
                "limits": {"max_model_calls": 30, "max_tokens": 16000, "timeout_s": 600},
            })
        );
        assert_eq!(
            line(ev[1].clone()),
            json!({
                "v": 1, "ev": "model_call", "n": 1, "ts": "2026-11-19T01:02:03Z",
                "ms": 1200,
                "request": {
                    "system_bytes": 10, "tools_count": 2, "tools_bytes": 20,
                    "summary_bytes": 0, "history_messages": 3, "history_bytes": 30,
                    "tool_result_bytes": 5, "images": 1, "context_editing": true,
                },
                "attempts": [{"input": 1, "output": 2, "cache_write": 3, "cache_read": 4}],
                "retries": 0, "stop_reason": "tool_use", "error_kind": null,
                "applied_edits": [{"kind": "clear_tool_uses_20250919", "cleared": 3, "cleared_input_tokens": 8000}],
                "context_editing_retry": false,
            })
        );
        assert_eq!(
            line(ev[2].clone()),
            json!({
                "v": 1, "ev": "tool", "n": 1, "name": "bash", "category": "command",
                "ms": 40, "ok": true, "input_excerpt": "{\"command\":\"ls\"}",
                "result_bytes": 15000, "truncated": false,
            })
        );
        assert_eq!(
            line(ev[3].clone()),
            json!({"v": 1, "ev": "quota_stop", "after_model_calls": 1})
        );
        assert_eq!(
            line(ev[4].clone()),
            json!({
                "v": 1, "ev": "run_end", "ts": "2026-11-19T01:02:03Z",
                "result": "reply", "model_calls": 1, "ms": 1500,
            })
        );
        assert_eq!(
            line(ev[5].clone()),
            json!({
                "v": 1, "ev": "compaction", "ts": "2026-11-19T01:02:03Z", "ms": 900,
                "model": "claude-haiku-5",
                "attempts": [{"input": 0, "output": 0, "cache_write": 0, "cache_read": 0}],
                "ok": true, "fallback": true, "trigger": "idle",
                "summary_chars": 2800, "summarized_tokens_est": 24000,
            })
        );
        // Lines read back into the same events.
        for e in ev {
            let text = serde_json::to_string(&TraceLine {
                v: 1,
                event: e.clone(),
            })
            .unwrap();
            let back: TraceLine = serde_json::from_str(&text).unwrap();
            assert_eq!(back.event, e);
        }
    }

    /// idle-warm-compaction 3.3: a `compaction` line written before the
    /// `trigger` field existed reads as a threshold compaction.
    #[test]
    fn compaction_lines_without_a_trigger_read_as_threshold() {
        let old = json!({
            "v": 1, "ev": "compaction", "ts": "2026-11-19T01:02:03Z", "ms": 900,
            "model": "claude-opus-5-5", "attempts": [], "ok": true, "fallback": false,
        });
        let line: TraceLine = serde_json::from_value(old).unwrap();
        let TraceEvent::Compaction(e) = line.event else {
            panic!("not a compaction event: {:?}", line.event);
        };
        assert_eq!(e.trigger, "threshold");
    }

    #[test]
    fn conversions_and_kinds() {
        let u = Usage {
            input_tokens: 1,
            output_tokens: 2,
            cache_creation_input_tokens: 3,
            cache_read_input_tokens: 4,
        };
        assert_eq!(
            TraceUsage::from(&u),
            TraceUsage {
                input: 1,
                output: 2,
                cache_write: 3,
                cache_read: 4
            }
        );
        let e = AppliedEdit {
            kind: "clear_thinking_20251015".into(),
            cleared_count: 2,
            cleared_input_tokens: 77,
        };
        assert_eq!(
            TraceEdit::from(&e),
            TraceEdit {
                kind: "clear_thinking_20251015".into(),
                cleared: 2,
                cleared_input_tokens: 77
            }
        );
        let secret = "PROMPT-FRAGMENT";
        for (err, kind) in [
            (
                ProviderError::Transient {
                    retry_after: None,
                    message: secret.into(),
                },
                "Transient",
            ),
            (ProviderError::Auth(secret.into()), "Auth"),
            (
                ProviderError::QuotaExhausted(secret.into()),
                "QuotaExhausted",
            ),
            (
                ProviderError::InvalidRequest(secret.into()),
                "InvalidRequest",
            ),
            (
                ProviderError::ContextTooLong(secret.into()),
                "ContextTooLong",
            ),
            (ProviderError::Other(secret.into()), "Other"),
        ] {
            assert_eq!(provider_error_kind(&err), kind);
        }
        assert_eq!(category_str(ToolCategory::Command), "command");
        assert_eq!(category_str(ToolCategory::GoogleDrive), "google_drive");
        assert_eq!(category_str(ToolCategory::Other), "other");
    }

    #[test]
    fn relative_path_is_dated_by_utc_start() {
        let late = DateTime::parse_from_rfc3339("2026-11-19T23:30:00-02:00")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            trace_relative_path("ten", "agk", late, "run1"),
            PathBuf::from("runs/ten/agk/2026-11-20/run1.jsonl")
        );
    }

    #[test]
    fn excerpt_cuts_on_characters_not_bytes() {
        // Short input is kept whole.
        assert_eq!(input_excerpt(&json!({"a": 1})), "{\"a\":1}");
        // 300 three-byte characters: the excerpt is 200 characters and
        // still valid UTF-8 with whole characters.
        let long = "字".repeat(300);
        let ex = input_excerpt(&json!({ "command": long }));
        assert_eq!(ex.chars().count(), INPUT_EXCERPT_CHARS);
        assert!(ex.starts_with("{\"command\":\"字字"));
        assert!(ex.ends_with('字'));
        // Prefix `{"command":"` is 12 characters, so 188 of the 300 remain.
        assert_eq!(ex.matches('字').count(), 188);
        // Emoji (4 bytes) right at the boundary.
        let s = format!("{}{}", "a".repeat(199), "😀😀");
        assert_eq!(excerpt(&s, 200), format!("{}😀", "a".repeat(199)));
        assert_eq!(excerpt("😀", 200), "😀");
        assert_eq!(excerpt("", 200), "");
    }

    #[test]
    fn request_sizes_match_hand_counts() {
        let system = vec![json!({"type": "text", "text": "sys"})];
        let tools = vec![
            json!({"name": "a"}),
            json!({"type": "bash_20250124", "name": "bash"}),
        ];
        let tool_result = json!({
            "type": "tool_result", "tool_use_id": "t1",
            "content": [
                {"type": "text", "text": "out"},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AA=="}},
            ],
        });
        let summary = "[先前對話摘要]\nS \"q\"";
        let messages = vec![
            json!({"role": "user", "content": [
                {"type": "text", "text": summary},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AA=="}},
            ]}),
            json!({"role": "assistant", "content": [
                {"type": "tool_use", "id": "t1", "name": "bash", "input": {}},
            ]}),
            json!({"role": "user", "content": [tool_result.clone()]}),
            json!({"role": "assistant", "content": "plain string content"}),
        ];
        let req = MessagesRequest {
            system: system.clone(),
            tools: tools.clone(),
            messages: messages.clone(),
            ..MessagesRequest::default()
        };
        let s = RequestSizes::measure(&req, Some(summary));

        let system_bytes = r#"[{"type":"text","text":"sys"}]"#.len() as u64;
        let tools_bytes = r#"[{"name":"a"},{"name":"bash","type":"bash_20250124"}]"#.len() as u64;
        // `"` is escaped (+1 each), `\n` is escaped (+1); Chinese characters
        // are 3 bytes each and not escaped.
        let summary_bytes = ("[先前對話摘要]".len() + 2 + "S \\\"q\\\"".len()) as u64;
        assert_eq!(summary_bytes, json_bytes(summary) - 2);
        let messages_bytes = serde_json::to_string(&messages).unwrap().len() as u64;
        let tool_result_bytes = serde_json::to_string(&tool_result).unwrap().len() as u64;
        assert_eq!(
            s,
            RequestSizes {
                system_bytes,
                tools_count: 2,
                tools_bytes,
                summary_bytes,
                history_messages: 4,
                history_bytes: messages_bytes - summary_bytes,
                tool_result_bytes,
                images: 2,
                context_editing: false,
            }
        );
        assert_eq!(system_bytes, 30);

        // Without a summary, no summary bytes; with context editing, flagged.
        let req = MessagesRequest {
            context_editing: Some(ContextEditing {
                trigger_input_tokens: 1,
                keep_tool_uses: 1,
                clear_at_least_input_tokens: 1,
                clear_tool_inputs: false,
                keep_thinking_turns: Some(1),
            }),
            ..req
        };
        let s = RequestSizes::measure(&req, None);
        assert_eq!(s.summary_bytes, 0);
        assert_eq!(s.history_bytes, messages_bytes);
        assert!(s.context_editing);
        // An empty request.
        let empty = RequestSizes::measure(&MessagesRequest::default(), None);
        assert_eq!(empty.system_bytes, 2);
        assert_eq!(empty.history_messages, 0);
        assert_eq!(empty.history_bytes, 2);
        assert_eq!(empty.images, 0);
    }

    #[test]
    fn file_is_created_lazily_with_private_permissions() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(trace_relative_path("t", "a", ts(), "run1"));
        let trace = Arc::new(RunTrace::new(&path));
        assert!(!path.exists());
        assert!(!tmp.path().join("runs").exists());
        for e in sample_events() {
            trace.event(e);
        }
        assert!(!trace.is_disabled());
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 7);
        assert!(text.ends_with('\n'));
        for (l, e) in lines.iter().zip(sample_events()) {
            let back: TraceLine = serde_json::from_str(l).unwrap();
            assert_eq!(back.v, 1);
            assert_eq!(back.event, e);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&path), 0o600);
            let mut dir = path.parent().unwrap();
            while dir != tmp.path() {
                assert_eq!(mode(dir), 0o700, "{}", dir.display());
                dir = dir.parent().unwrap();
            }
        }
        // A second writer for the same path appends.
        RunTrace::new(&path).event(sample_events().remove(3));
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 8);
    }

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl Write for Capture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[cfg(unix)]
    #[test]
    fn unwritable_directory_warns_once_and_never_panics() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let ro = tmp.path().join("ro");
        std::fs::create_dir(&ro).unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o500)).unwrap();
        // Root ignores directory permissions; nothing to test then.
        if std::fs::write(ro.join("probe"), b"").is_ok() {
            return;
        }
        let path = ro.join("runs/t/a/2026-11-19/run1.jsonl");
        let trace = RunTrace::new(&path);
        let capture = Capture::default();
        let sink = capture.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(move || sink.clone())
            .finish();
        agents_core::testing::ensure_log_capture();
        tracing::subscriber::with_default(subscriber, || {
            for e in sample_events() {
                trace.event(e);
            }
        });
        assert!(trace.is_disabled());
        assert!(!path.exists());
        let logs = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        assert_eq!(
            logs.matches("cannot write the run trace").count(),
            1,
            "{logs}"
        );
        assert!(logs.contains("WARN"), "{logs}");
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
}
