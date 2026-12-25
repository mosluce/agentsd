//! The agent tool loop (design D1, tasks 6.3-6.6).

use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::{Duration, Instant};

use agents_core::agent::Effort;
use agents_core::config::{CompactionConfig, ContextEditingConfig, LimitsConfig};
use agents_core::sandbox::{SandboxError, ToolSandbox};
use agents_core::tool::{
    DEFAULT_TOOL_EXEC_TIMEOUT, LazySandbox, Tool, ToolContext, ToolFatal, ToolOutput,
};
use agents_core::{AgentSpec, PlatformModel, RunId, effective_model};
use agents_model::{
    AppliedEdit, ContextEditing, CreateOutcome, DEFAULT_MAX_TOKENS, MessagesRequest,
    MessagesResponse, ModelProvider, ProviderError, ProviderKind, ProviderSet, StopReason, Usage,
    model_family, provider_model_id, supports_image_input,
};
use agents_store::{
    AgentStore, CallKind, CompactionRecord, CompactionTrigger, Conversation, ConversationId,
    CredentialSource, KeyCallOutcome, KeyStatus, MessageRole, NewImage, Store, StoreError,
    StoredMessage,
};
use futures::FutureExt;
use serde_json::Value;

use crate::budget::{BudgetGuard, Unlimited};
use crate::compaction::{
    Flights, IdleTimers, Job, LastRequest, LastRequests, idle_wait, prompt_tokens,
    request_history_with_summary, supports_compaction,
};
use crate::history::{
    NOT_EXECUTED, NOT_EXECUTED_TRUNCATED, ToolUse, error_results, interrupted_repair,
    tool_result_block, tool_uses, truncate_content,
};
use crate::images::{InputImage, hydrate_images, wanted_images};
use crate::metering::Pricing;
use crate::outcome::{RunOutcome, RunResult};
use crate::progress::{RunEvent, RunObserver};
use crate::prompt::{self, MessageContext};
use crate::registry::{ToolRegistry, unknown_tool};
use crate::resolver::{PlatformResolver, ProviderResolver, ResolvedProvider, TenantKeyRef};
use crate::tools::TRUNCATION_NOTE;
use crate::trace::{
    ModelCallEvent, QuotaStopEvent, RequestSizes, RunTrace, ToolEvent, TraceEdit, TraceEvent,
    TraceUsage, category_str, input_excerpt, provider_error_kind,
};

/// Default `max_model_calls` per run.
pub const DEFAULT_MAX_MODEL_CALLS: u32 = 50;
/// Default `tool_result_max_bytes` (100 KiB).
pub const DEFAULT_TOOL_RESULT_MAX_BYTES: usize = 100 * 1024;
/// Default run timeout.
pub const DEFAULT_RUN_TIMEOUT: Duration = Duration::from_secs(600);

/// Bounds of one run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoopLimits {
    /// Maximum number of model calls per run (including a context-lost
    /// retry).
    pub max_model_calls: u32,
    /// Maximum size of one tool result's content, in bytes. Tools truncate
    /// themselves; the loop enforces it again as a safety net.
    pub tool_result_max_bytes: usize,
    /// Per-exec timeout handed to sandbox tools.
    pub exec_timeout: Duration,
    /// Bound on the whole run: every model call and tool execution.
    pub run_timeout: Duration,
    /// `max_tokens` of every model request.
    pub max_tokens: u32,
    /// Images expanded per model request, newest first; older ones become
    /// text placeholders (agent-image-input D5).
    pub image_history_max: usize,
}

impl Default for LoopLimits {
    fn default() -> Self {
        Self {
            max_model_calls: DEFAULT_MAX_MODEL_CALLS,
            tool_result_max_bytes: DEFAULT_TOOL_RESULT_MAX_BYTES,
            exec_timeout: DEFAULT_TOOL_EXEC_TIMEOUT,
            run_timeout: DEFAULT_RUN_TIMEOUT,
            max_tokens: DEFAULT_MAX_TOKENS,
            image_history_max: crate::images::DEFAULT_IMAGE_HISTORY_MAX,
        }
    }
}

impl LoopLimits {
    /// Limits from the `[limits]` table.
    pub fn from_config(limits: &LimitsConfig) -> Self {
        Self {
            max_model_calls: limits.max_model_calls,
            tool_result_max_bytes: limits.tool_result_max_bytes,
            run_timeout: Duration::from_secs(limits.run_timeout_secs),
            image_history_max: limits.image_history_max,
            ..Self::default()
        }
    }
}

/// Which conversation a run belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConversationTarget {
    /// Continue the active conversation for the key (creating it if none):
    /// chat messages in a thread / channel.
    Continue {
        channel_kind: String,
        conversation_key: String,
    },
    /// Always start a new, empty conversation under the key (any active one
    /// is superseded): scheduled runs.
    New {
        channel_kind: String,
        conversation_key: String,
    },
}

/// Input of one run.
pub struct RunInput<'a> {
    pub agent: &'a AgentSpec,
    pub run_id: RunId,
    pub conversation: ConversationTarget,
    /// The incoming message (or the schedule's prompt).
    pub user_text: String,
    /// Dynamic context (time, sender) put into the user message.
    pub context: MessageContext,
    /// Exactly the tools this run may use (sandbox tools and the agent's
    /// enabled connector tools).
    pub tools: Vec<Arc<dyn Tool>>,
    pub sandbox: Arc<dyn ToolSandbox>,
    /// Receives the run's progress events (chat runs); `None` for runs
    /// nobody watches (schedules).
    pub observer: Option<Arc<dyn RunObserver>>,
    /// The agent's skills index (agent-skills D2): names and descriptions of
    /// its active skills, sorted by name key. Put into the system prompt as
    /// a final "# Skills" block; empty leaves the prompt unchanged.
    pub skills: Vec<prompt::SkillSummary>,
    /// The run's trace file (run-cost-trace D3): the caller writes
    /// `run_start` / `run_end`, the loop its `model_call`, `tool` and
    /// `quota_stop` events, and the run's background compaction its
    /// `compaction` events. `None`: the run is not traced.
    pub trace: Option<Arc<RunTrace>>,
}

/// Runs agents: holds the provider resolver, the store, the price table,
/// the platform limits and the spending guard.
pub struct AgentLoop {
    resolver: Arc<dyn ProviderResolver>,
    store: Store,
    pricing: Pricing,
    limits: LoopLimits,
    budget: Arc<dyn BudgetGuard>,
    /// Platform capabilities the system prompt may mention
    /// (drive-connector-onboarding D3).
    features: prompt::PlatformFeatures,
    /// Output-format hints per channel kind (discord-markdown-tables D2).
    hints: prompt::ChannelHints,
    /// Runs of history sent per channel kind (line-history-window D3);
    /// kinds without an entry send the whole history.
    history_windows: std::collections::BTreeMap<String, usize>,
    /// Context editing sent with every Claude-family model call
    /// (context-editing D1/D2); `None`: never.
    context_editing: Option<ContextEditing>,
    /// Background compaction of long conversations (conversation-
    /// compaction D2-D8); `None`: stored compactions are not used and no
    /// new ones are made.
    compaction: Option<CompactionConfig>,
    /// Compactions in progress (one per conversation).
    flights: Flights,
    /// Each conversation's last model request and reply, for cached
    /// summary requests (idle-warm-compaction D1).
    last_requests: LastRequests,
    /// Pending idle compactions, one per conversation (idle-warm-compaction
    /// D3).
    idle_timers: IdleTimers,
    /// The model and effort of runs without a tenant key
    /// (platform-fixed-model D2). `None` only in loops built without
    /// [`AgentLoop::with_platform_model`] (tests): platform runs then keep
    /// the agent's model, which needs a price.
    platform_model: Option<PlatformModel>,
}

/// What [`AgentLoop::resolve`] picked for a run.
struct Resolved {
    provider: ResolvedProvider,
    model: String,
    effort: Effort,
}

/// What a run of an agent would use, as far as it can be known before the
/// run starts (see [`AgentLoop::planned_run`]; the `run_start` trace event,
/// run-cost-trace D4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedRun {
    pub model: String,
    pub effort: Effort,
    /// `None` when no provider serves the model's family.
    pub provider: Option<ProviderKind>,
    pub source: CredentialSource,
}

/// The context editing parameters of the `[model_provider.context_editing]`
/// table, or `None` when it is disabled (context-editing D1).
pub fn context_editing_from_config(config: &ContextEditingConfig) -> Option<ContextEditing> {
    config.enabled.then_some(ContextEditing {
        trigger_input_tokens: config.trigger_input_tokens,
        keep_tool_uses: config.keep_tool_uses,
        clear_at_least_input_tokens: config.clear_at_least_input_tokens,
        clear_tool_inputs: config.clear_tool_inputs,
        keep_thinking_turns: config.keep_thinking_turns,
    })
}

/// Mutable state of a run that outlives a timed-out or cancelled loop
/// future, so the cleanup path knows where the run stopped.
#[derive(Debug, Default)]
struct RunState {
    conversation: Option<ConversationId>,
    context_lost: bool,
    model_calls: u32,
    /// Whose credentials the run uses (set once resolved).
    source: Option<CredentialSource>,
    /// The tenant key the run uses, with its status as last known.
    key: Option<TenantKeyRef>,
    /// Images of this run's user message that were stored and referenced
    /// (agent-image-input D8; a count only, never their content).
    images_sent: usize,
    /// The provider rejected context editing in this run; later calls of
    /// the run are sent without it (context-editing design, Risks).
    context_editing_rejected: bool,
    /// The conversation the run ended in (with its channel key, to check
    /// later that it was not superseded).
    conversation_ref: Option<Conversation>,
    /// Prompt size (input + cache read + cache creation) of the run's last
    /// successful model call (conversation-compaction D2).
    last_prompt_tokens: u64,
    /// The run's final model request and its reply, when the reply ended
    /// the run without a tool call (idle-warm-compaction D1).
    last_request: Option<LastRequest>,
}

/// Image bytes loaded during one conversation attempt of a run, so every
/// model call does not reload them (agent-image-input D5).
#[derive(Default)]
struct ImageCache {
    /// sha256 → (media type, bytes).
    loaded: std::collections::HashMap<String, (String, Vec<u8>)>,
    /// References the store answered as unknown.
    missing: std::collections::HashSet<String>,
}

/// Static parts of a run shared by all its turns.
struct Turn<'a> {
    agent: &'a AgentSpec,
    /// The provider resolved for this run; every call uses it.
    provider: Arc<dyn ModelProvider>,
    source: CredentialSource,
    /// The model and effort every call of the run uses: the agent's with a
    /// tenant key, the platform's otherwise (platform-fixed-model D2).
    model: String,
    effort: Effort,
    run_id: RunId,
    registry: &'a ToolRegistry,
    sandbox: &'a LazySandbox,
    system: Vec<Value>,
    tools: Vec<Value>,
    /// Progress observer of the run (design D1 of discord-progress-feedback).
    observer: Option<Arc<dyn RunObserver>>,
    /// Runs of history sent with each call (line-history-window D3);
    /// `None`: all of them.
    history_runs: Option<usize>,
    /// The run's trace (run-cost-trace D3); `None`: not traced.
    trace: Option<Arc<RunTrace>>,
}

impl Turn<'_> {
    /// Reports `event` to the run's observer, if any. Observers are called
    /// synchronously and must return immediately; nothing is held locked
    /// across the call, and a panicking observer is logged and otherwise
    /// ignored so it cannot take the run down.
    fn emit(&self, event: RunEvent) {
        let Some(observer) = &self.observer else {
            return;
        };
        if std::panic::catch_unwind(AssertUnwindSafe(|| observer.on_event(event))).is_err() {
            tracing::error!(
                agent = %self.agent.id,
                run_id = %self.run_id,
                "progress observer panicked"
            );
        }
    }

    /// Appends the event `event` builds to the run's trace, if any (never
    /// fails; nothing is built for an untraced run).
    fn trace(&self, event: impl FnOnce() -> TraceEvent) {
        if let Some(trace) = &self.trace {
            trace.event(event());
        }
    }
}

fn effort_str(effort: Effort) -> &'static str {
    match effort {
        Effort::Low => "low",
        Effort::Medium => "medium",
        Effort::High => "high",
        Effort::Xhigh => "xhigh",
        Effort::Max => "max",
    }
}

/// Logs the context edits the provider applied to one call
/// (context-editing D3): kinds, counts and tokens only, never content.
/// Nothing is logged when no edit was applied.
fn log_applied_edits(turn: &Turn<'_>, edits: &[AppliedEdit]) {
    for edit in edits {
        tracing::info!(
            agent = %turn.agent.id,
            run_id = %turn.run_id,
            kind = %edit.kind,
            cleared = edit.cleared_count,
            cleared_input_tokens = edit.cleared_input_tokens,
            "context edited"
        );
    }
}

/// Text of the `tool_result` for a tool that panicked.
pub const TOOL_PANICKED: &str = "tool failed unexpectedly";

/// Runs one tool call; a panicking tool becomes an error result (and an
/// error log) instead of taking the run down.
async fn call_guarded(
    tool: &dyn Tool,
    ctx: &ToolContext<'_>,
    call: &ToolUse,
) -> Result<ToolOutput, ToolFatal> {
    match AssertUnwindSafe(tool.call(ctx, call.input.clone()))
        .catch_unwind()
        .await
    {
        Ok(result) => result,
        Err(panic) => {
            let message = panic
                .downcast_ref::<&str>()
                .map(|s| (*s).to_owned())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_default();
            tracing::error!(
                agent = %ctx.agent.id,
                run_id = %ctx.run_id,
                tool = %call.name,
                panic = %message,
                "tool panicked"
            );
            Ok(ToolOutput::error(TOOL_PANICKED))
        }
    }
}

/// Reports that `call` starts (category only, never its input).
fn started(turn: &Turn<'_>, call: &ToolUse) {
    turn.emit(RunEvent::ToolStarted {
        id: call.id.clone(),
        category: turn.registry.category(&call.name),
    });
}

/// Reports that `call` finished (success flag only, never its output).
fn finished(turn: &Turn<'_>, call: &ToolUse, ok: bool) {
    turn.emit(RunEvent::ToolFinished {
        id: call.id.clone(),
        ok,
    });
}

/// Whether a tool call result counts as a success in progress events.
fn succeeded(result: &Result<ToolOutput, ToolFatal>) -> bool {
    matches!(result, Ok(out) if !out.is_error)
}

/// Whether an `InvalidRequest` says the stored conversation history itself
/// is unusable (e.g. a thinking block signature that no longer verifies, or
/// tool calls and results that do not match). Such a history will be
/// rejected again on every call, so the run continues in a new conversation
/// like on `ContextTooLong`. Other invalid requests stay provider errors.
pub(crate) fn history_rejected(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    (m.contains("thinking") && m.contains("signature"))
        || m.contains("invalid signature")
        || m.contains("invalid history")
        || (m.contains("tool_use") && m.contains("tool_result"))
}

/// Whether an `InvalidRequest` rejects the request's context editing (the
/// `context_management` field, its edits or the beta header), e.g. a
/// provider or region without the beta. Such a call is retried once
/// without context editing. Other invalid requests stay provider errors.
pub(crate) fn context_editing_rejected(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    m.contains("context_management")
        || m.contains("context-management")
        || m.contains("clear_tool_uses")
        || m.contains("clear_thinking")
        || m.contains("anthropic-beta")
}

/// Whether runs on `kind` send context editing: the Claude providers
/// (Anthropic API, Bedrock), never OpenAI.
fn supports_context_editing(kind: ProviderKind) -> bool {
    match kind {
        ProviderKind::Anthropic | ProviderKind::Bedrock => true,
        ProviderKind::OpenAi => false,
    }
}

/// Whole milliseconds of `d`, saturating.
fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// The `model_call` trace event of one call (run-cost-trace D4): the
/// request is measured before it is sent, the event written once its
/// outcome is known. Does nothing for an untraced run.
struct CallTrace {
    started: Option<(chrono::DateTime<chrono::Utc>, Instant, RequestSizes)>,
}

impl CallTrace {
    fn start(turn: &Turn<'_>, req: &MessagesRequest, summary: Option<&str>) -> Self {
        Self {
            started: turn.trace.as_ref().map(|_| {
                (
                    chrono::Utc::now(),
                    Instant::now(),
                    RequestSizes::measure(req, summary),
                )
            }),
        }
    }

    /// Writes the event of call `n`: per-attempt usage, the retry count,
    /// the stop reason or the provider error's variant name (never its
    /// message) and the context edits the provider applied.
    fn finish(self, turn: &Turn<'_>, n: u32, outcome: &CreateOutcome, editing_retry: bool) {
        let Some((ts, begun, request)) = self.started else {
            return;
        };
        let (stop_reason, error_kind, applied_edits) = match &outcome.result {
            Ok(r) => (
                Some(r.stop_reason.as_str().to_owned()),
                None,
                r.applied_edits.iter().map(TraceEdit::from).collect(),
            ),
            Err(e) => (None, Some(provider_error_kind(e).to_owned()), Vec::new()),
        };
        turn.trace(|| {
            TraceEvent::ModelCall(ModelCallEvent {
                n,
                ts,
                ms: millis(begun.elapsed()),
                request,
                attempts: outcome.attempts.iter().map(TraceUsage::from).collect(),
                retries: u32::try_from(outcome.attempts.len().saturating_sub(1))
                    .unwrap_or(u32::MAX),
                stop_reason,
                error_kind,
                applied_edits,
                context_editing_retry: editing_retry,
            })
        });
    }
}

fn internal(context: &str, err: StoreError) -> RunResult {
    RunResult::Internal(format!("{context}: {err}"))
}

impl AgentLoop {
    /// A loop whose runs all use the platform `provider` (for the models of
    /// its family; other families are unavailable).
    pub fn new(
        provider: Arc<dyn ModelProvider>,
        store: Store,
        pricing: Pricing,
        limits: LoopLimits,
    ) -> Self {
        Self::with_resolver(
            Arc::new(PlatformResolver::new(ProviderSet::single(provider))),
            store,
            pricing,
            limits,
        )
    }

    /// A loop that picks each run's provider and credential source with
    /// `resolver` (tenant-byok-providers design D3).
    pub fn with_resolver(
        resolver: Arc<dyn ProviderResolver>,
        store: Store,
        pricing: Pricing,
        limits: LoopLimits,
    ) -> Self {
        Self {
            resolver,
            store,
            pricing,
            limits,
            budget: Arc::new(Unlimited),
            features: prompt::PlatformFeatures::default(),
            hints: prompt::ChannelHints::default(),
            history_windows: std::collections::BTreeMap::new(),
            context_editing: None,
            compaction: None,
            flights: Flights::default(),
            last_requests: LastRequests::default(),
            idle_timers: IdleTimers::default(),
            platform_model: None,
        }
    }

    /// Compacts long conversations of runs on a Claude provider in the
    /// background and sends compacted histories (conversation-compaction).
    /// `None` or `enabled = false` (the default is `None`): no compaction,
    /// and stored compactions are not used (the full history is sent).
    pub fn with_compaction(mut self, config: Option<CompactionConfig>) -> Self {
        self.compaction = config.filter(|c| c.enabled);
        self
    }

    /// Waits until every background compaction started so far has finished
    /// (for tests and orderly shutdowns; runs never wait for them).
    pub async fn wait_for_compactions(&self) {
        self.flights.wait_idle().await;
    }

    /// The last model request kept for `conversation` (for tests;
    /// idle-warm-compaction D1).
    #[cfg(any(test, feature = "testing"))]
    pub fn kept_request(&self, conversation: ConversationId) -> Option<MessagesRequest> {
        self.last_requests.get(conversation).map(|l| l.request)
    }

    /// Whether an idle compaction of `conversation` is scheduled and has
    /// not fired yet (for tests; idle-warm-compaction D3).
    #[cfg(any(test, feature = "testing"))]
    pub fn idle_compaction_pending(&self, conversation: ConversationId) -> bool {
        self.idle_timers.pending(conversation)
    }

    /// Runs without a tenant key for their agent's model family use
    /// `platform`'s model and effort with platform credentials, whatever
    /// the agent was saved with (platform-fixed-model D2). The daemon
    /// always sets it; its model must have a price in the loop's table.
    pub fn with_platform_model(mut self, platform: PlatformModel) -> Self {
        self.platform_model = Some(platform);
        self
    }

    pub fn platform_model(&self) -> Option<&PlatformModel> {
        self.platform_model.as_ref()
    }

    /// Sends `editing` with every model call of runs on a Claude provider
    /// (Anthropic API, Bedrock, also with a tenant key); `None` (the
    /// default) never sends it. OpenAI runs never carry it.
    pub fn with_context_editing(mut self, editing: Option<ContextEditing>) -> Self {
        self.context_editing = editing;
        self
    }

    /// Checks `budget` before every model call and reports every metered
    /// cost to it. Without one, spending is not limited.
    pub fn with_budget(mut self, budget: Arc<dyn BudgetGuard>) -> Self {
        self.budget = budget;
        self
    }

    /// Platform capabilities the system prompt mentions to agents that have
    /// not enabled them (default: none).
    pub fn with_platform_features(mut self, features: prompt::PlatformFeatures) -> Self {
        self.features = features;
        self
    }

    /// Output-format hints the system prompt includes for runs on each
    /// channel kind (default: none).
    pub fn with_channel_hints(mut self, hints: prompt::ChannelHints) -> Self {
        self.hints = hints;
        self
    }

    /// Sends conversations of `channel_kind` only the messages of their
    /// last `runs` runs (line-history-window D1/D3); `0` removes the
    /// window. Kinds without a window send the whole history.
    pub fn with_history_window(mut self, channel_kind: impl Into<String>, runs: usize) -> Self {
        let kind = channel_kind.into();
        if runs == 0 {
            self.history_windows.remove(&kind);
        } else {
            self.history_windows.insert(kind, runs);
        }
        self
    }

    pub fn limits(&self) -> &LoopLimits {
        &self.limits
    }

    pub fn pricing(&self) -> &Pricing {
        &self.pricing
    }

    pub fn resolver(&self) -> &Arc<dyn ProviderResolver> {
        &self.resolver
    }

    /// Whether `model` can be used with platform credentials: it is the
    /// platform model (when one is set), it is in the platform's model
    /// catalog, the platform has a provider for its family and the price
    /// table has a price for it with that provider.
    pub fn model_available(&self, model: &str) -> bool {
        if self
            .platform_model
            .as_ref()
            .is_some_and(|p| p.model != model)
        {
            return false;
        }
        model_family(model)
            .and_then(|family| self.resolver.platform_kind(family))
            .is_some_and(|kind| crate::metering::model_available(kind, &self.pricing, model))
    }

    /// The credential source a run of `agent` would use now (`None`: its
    /// model is unavailable to the tenant). Cheap: no key is decrypted.
    /// Errors are store failures.
    pub async fn planned_source(
        &self,
        agent: &AgentSpec,
    ) -> Result<Option<CredentialSource>, StoreError> {
        self.resolver
            .planned_source(agent.tenant_id, &agent.model)
            .await
    }

    /// The model, effort, provider kind and credential source a run of
    /// `agent` would use now, decided like the run's own resolution but
    /// without building a provider or decrypting a key (for the
    /// `run_start` trace event). `None`: the model is unavailable to the
    /// tenant. Errors are store failures.
    pub async fn planned_run(&self, agent: &AgentSpec) -> Result<Option<PlannedRun>, StoreError> {
        let tenant_key = match self.planned_source(agent).await? {
            Some(source) => source == CredentialSource::Tenant,
            // Without a platform model nothing serves the agent's model.
            None if self.platform_model.is_none() => return Ok(None),
            None => false,
        };
        let (model, effort) = match &self.platform_model {
            Some(platform) => {
                let e = effective_model(&agent.model, agent.effort, tenant_key, platform);
                (e.model.to_owned(), e.effort)
            }
            None => (agent.model.clone(), agent.effort),
        };
        let provider = model_family(&model).and_then(|family| {
            if tenant_key {
                // Tenant keys are Anthropic API or OpenAI API keys.
                Some(match family {
                    agents_model::ModelFamily::Claude => ProviderKind::Anthropic,
                    agents_model::ModelFamily::OpenAi => ProviderKind::OpenAi,
                })
            } else {
                self.resolver.platform_kind(family)
            }
        });
        Ok(Some(PlannedRun {
            model,
            effort,
            provider,
            source: if tenant_key {
                CredentialSource::Tenant
            } else {
                CredentialSource::Platform
            },
        }))
    }

    /// Resolves the provider, model and effort of a run (tenant-byok D3,
    /// platform-fixed-model D2): with a tenant key for the agent model's
    /// family, that key, the agent's model and effort (the catalog must map
    /// the model for the provider); otherwise platform credentials with the
    /// platform model and effort.
    async fn resolve(&self, agent: &AgentSpec) -> Result<Resolved, RunResult> {
        let unavailable = || RunResult::ModelUnavailable {
            model: agent.model.clone(),
        };
        let resolved = match self.resolver.resolve(agent.tenant_id, &agent.model).await {
            Ok(r) => r,
            Err(e) => return Err(internal("cannot resolve the model provider", e)),
        };
        let tenant_key = resolved
            .as_ref()
            .is_some_and(|r| r.source == CredentialSource::Tenant);
        let Some(platform) = &self.platform_model else {
            // No platform model (tests): the agent's model either way, a
            // platform one needing a price.
            let resolved = resolved.ok_or_else(unavailable)?;
            let kind = resolved.provider.kind();
            let usable = match resolved.source {
                CredentialSource::Tenant => provider_model_id(kind, &agent.model).is_some(),
                CredentialSource::Platform => {
                    crate::metering::model_available(kind, &self.pricing, &agent.model)
                }
            };
            return if usable {
                Ok(Resolved {
                    provider: resolved,
                    model: agent.model.clone(),
                    effort: agent.effort,
                })
            } else {
                Err(unavailable())
            };
        };
        let effective = effective_model(&agent.model, agent.effort, tenant_key, platform);
        let provider = match resolved {
            Some(r) if tenant_key => r,
            _ => model_family(&platform.model)
                .and_then(|family| self.resolver.platform(family))
                .ok_or_else(|| RunResult::ModelUnavailable {
                    model: platform.model.clone(),
                })?,
        };
        if provider_model_id(provider.provider.kind(), effective.model).is_none() {
            return Err(RunResult::ModelUnavailable {
                model: effective.model.to_owned(),
            });
        }
        Ok(Resolved {
            model: effective.model.to_owned(),
            effort: effective.effort,
            provider,
        })
    }

    /// Runs one agent execution to completion (or timeout).
    pub async fn run(&self, input: RunInput<'_>) -> RunOutcome {
        self.run_until(input, std::future::pending()).await
    }

    /// Like [`AgentLoop::run`], but stops with [`RunResult::Cancelled`] as
    /// soon as `cancel` completes.
    ///
    /// On timeout or cancellation the in-flight model call and tool exec are
    /// dropped (which aborts them). On every exit path the run's sandbox is
    /// stopped (container removed) and the history is left continuable.
    pub async fn run_until(
        &self,
        input: RunInput<'_>,
        cancel: impl Future<Output = ()>,
    ) -> RunOutcome {
        let RunInput {
            agent,
            run_id,
            conversation,
            mut user_text,
            mut context,
            tools,
            sandbox,
            observer,
            skills,
            trace,
        } = input;
        let mut state = RunState::default();

        // Resolved once per run (not at startup): the price table, the
        // catalog or the tenant's keys may no longer cover a model an agent
        // was saved with. Every call of the run uses this provider.
        let Resolved {
            provider: resolved,
            model,
            effort,
        } = match self.resolve(agent).await {
            Ok(r) => r,
            Err(result) => return self.finish(agent, run_id, state, result),
        };
        state.source = Some(resolved.source);
        state.key = resolved.key;

        let registry = match ToolRegistry::new(tools) {
            Ok(r) => r,
            Err(e) => {
                let outcome = self.finish(agent, run_id, state, RunResult::Internal(e.to_string()));
                return outcome;
            }
        };
        let lazy = LazySandbox::new(sandbox, agent.clone(), run_id, self.limits.exec_timeout);

        let channel_kind = match &conversation {
            ConversationTarget::Continue { channel_kind, .. }
            | ConversationTarget::New { channel_kind, .. } => channel_kind.as_str(),
        };
        // line-group-skill-edit-mode D6: the skills section follows the
        // tools actually offered, so prompt and tools always agree.
        let skill_edits_offered = registry.get(prompt::SKILL_WRITE_TOOL).is_some();
        // image-generation D8: likewise, the image section only when the
        // run offers the image tool.
        let image_generation_offered = registry.get(prompt::IMAGE_TOOL).is_some();
        let system = prompt::system_blocks_for(
            agent,
            &self.features,
            self.hints.get(channel_kind),
            &skills,
            skill_edits_offered,
            image_generation_offered,
        );

        // Store the message's images before the conversation is driven, so
        // the stored user message only carries references (design D4). An
        // image that cannot be stored is left out with a note.
        if !context.images.is_empty() {
            let images = std::mem::take(&mut context.images);
            let (stored, failed) = self.store_images(agent, run_id, images).await;
            for name in failed {
                user_text.push_str("\n\n");
                user_text.push_str(&crate::images::not_processed_note(&name));
            }
            state.images_sent = stored.len();
            context.images = stored;
        }

        let result = {
            let turn = Turn {
                agent,
                provider: resolved.provider.clone(),
                source: resolved.source,
                model,
                effort,
                run_id,
                registry: &registry,
                sandbox: &lazy,
                system,
                tools: registry.definitions(),
                observer,
                history_runs: self.history_windows.get(channel_kind).copied(),
                trace,
            };
            let user = prompt::user_content(&user_text, &context);
            let work = self.drive(&turn, conversation, user, &mut state);
            let result = tokio::select! {
                biased;
                () = cancel => RunResult::Cancelled,
                r = tokio::time::timeout(self.limits.run_timeout, work) => {
                    r.unwrap_or(RunResult::TimedOut)
                }
            };
            // `work` is dropped here: an in-flight provider call or exec is
            // aborted before the sandbox is stopped below.
            let last = state.last_request.take();
            if let Some(last) = self.start_compaction(&turn, &state, &result, last) {
                self.schedule_idle_compaction(&turn, &state, &last);
                self.keep_last_request(&turn, &state, last);
            }
            result
        };

        if matches!(result, RunResult::TimedOut | RunResult::Cancelled)
            && let Some(conversation) = state.conversation
        {
            // Answer tool calls left without results right away; the next
            // run would do the same.
            if let Err(e) = self.repair_interrupted(agent, conversation).await {
                tracing::warn!(agent = %agent.id, %run_id, error = %e, "cannot repair history after interrupted run");
            }
        }
        if let Err(e) = lazy.stop().await {
            tracing::warn!(agent = %agent.id, %run_id, error = %e, "cannot stop run sandbox");
        }
        self.finish(agent, run_id, state, result)
    }

    /// Starts a background compaction of the run's conversation when every
    /// trigger condition holds (conversation-compaction D2): compaction is
    /// on, the run completed on a Claude provider, its last call's prompt
    /// reached `trigger_prompt_tokens` and no compaction of the
    /// conversation is running. The quota and whether the conversation was
    /// superseded are checked by the task. Never waits for it.
    ///
    /// `last` is the run's final request and reply (idle-warm-compaction
    /// D1): a started compaction takes it for a cached summary request;
    /// otherwise it is handed back to be kept. Nothing is handed back for
    /// a run that did not succeed or is never compacted.
    fn start_compaction(
        &self,
        turn: &Turn<'_>,
        state: &RunState,
        result: &RunResult,
        last: Option<LastRequest>,
    ) -> Option<LastRequest> {
        let config = self.compaction.as_ref()?;
        if !result.is_success() || !supports_compaction(turn.provider.kind()) {
            return None;
        }
        if state.last_prompt_tokens < config.trigger_prompt_tokens {
            return last;
        }
        let conversation = state.conversation_ref.clone()?;
        let Some(flight) = self.flights.claim(conversation.id) else {
            tracing::debug!(
                agent = %turn.agent.id,
                run_id = %turn.run_id,
                conversation = %conversation.id,
                "a compaction of this conversation is already running"
            );
            return last;
        };
        tracing::info!(
            agent = %turn.agent.id,
            run_id = %turn.run_id,
            conversation = %conversation.id,
            prompt_tokens = state.last_prompt_tokens,
            "starting conversation compaction"
        );
        let job = self.compaction_job(
            turn,
            state,
            conversation,
            config,
            last,
            CompactionTrigger::Threshold,
        );
        self.flights.spawn(job.run(flight));
        None
    }

    /// The compaction of the run's `conversation` (it runs on the run's
    /// provider and credentials, and is traced in the run's trace).
    fn compaction_job(
        &self,
        turn: &Turn<'_>,
        state: &RunState,
        conversation: Conversation,
        config: &CompactionConfig,
        last: Option<LastRequest>,
        trigger: CompactionTrigger,
    ) -> Job {
        Job {
            store: self.store.clone(),
            pricing: self.pricing.clone(),
            budget: self.budget.clone(),
            provider: turn.provider.clone(),
            source: turn.source,
            // The summary call uses the run's model and effort (unless
            // another summary model is configured), which are the
            // platform's without a tenant key (platform-fixed-model,
            // compaction-platform-summary D2).
            agent: AgentSpec {
                model: turn.model.clone(),
                effort: turn.effort,
                ..turn.agent.clone()
            },
            run_id: turn.run_id,
            conversation,
            effort: effort_str(turn.effort),
            config: config.clone(),
            prompt_tokens_before: state.last_prompt_tokens,
            trace: turn.trace.clone(),
            last,
            trigger,
        }
    }

    /// Schedules the idle compaction of the run's conversation
    /// (idle-warm-compaction D3), for a successful run whose final request
    /// is kept (`last`): idle compaction is on, and the last call's prompt
    /// reached `idle_min_prompt_tokens` but not `trigger_prompt_tokens`
    /// (then a threshold compaction was due instead). The timer fires
    /// `idle_after_secs` after the start of that call and is given up past
    /// 280 s; the next run of the conversation cancels it. When it fires,
    /// the compaction claims the conversation like a threshold one and
    /// takes the kept request; the quota and whether the conversation was
    /// superseded are checked by the job.
    fn schedule_idle_compaction(&self, turn: &Turn<'_>, state: &RunState, last: &LastRequest) {
        let Some(config) = &self.compaction else {
            return;
        };
        if !config.idle_enabled
            || state.last_prompt_tokens < config.idle_min_prompt_tokens
            || state.last_prompt_tokens >= config.trigger_prompt_tokens
        {
            return;
        }
        let Some(conversation) = state.conversation_ref.clone() else {
            return;
        };
        let id = conversation.id;
        let job = self.compaction_job(
            turn,
            state,
            conversation,
            config,
            None,
            CompactionTrigger::Idle,
        );
        let started = last.started_at;
        let after = Duration::from_secs(config.idle_after_secs);
        let flights = self.flights.clone();
        let kept = self.last_requests.clone();
        tracing::debug!(
            agent = %turn.agent.id,
            run_id = %turn.run_id,
            conversation = %id,
            prompt_tokens = state.last_prompt_tokens,
            idle_after_secs = config.idle_after_secs,
            "idle compaction scheduled"
        );
        self.idle_timers.schedule(id, async move {
            let (agent, run_id) = (job.agent.id.clone(), job.run_id);
            if !idle_wait(started, after).await {
                tracing::info!(
                    %agent,
                    %run_id,
                    conversation = %id,
                    "idle compaction given up: the cached prefix may have expired"
                );
                return;
            }
            let Some(flight) = flights.claim(id) else {
                tracing::debug!(
                    %agent,
                    %run_id,
                    conversation = %id,
                    "idle compaction skipped: a compaction is running or suspended"
                );
                return;
            };
            // Still kept: the next run of the conversation removes it (and
            // cancels this timer).
            let Some(last) = kept.take(id) else {
                return;
            };
            tracing::info!(
                %agent,
                %run_id,
                conversation = %id,
                prompt_tokens = job.prompt_tokens_before,
                "starting idle conversation compaction"
            );
            flights.spawn(
                Job {
                    last: Some(last),
                    ..job
                }
                .run(flight),
            );
        });
    }

    /// Keeps the run's final request and reply for its conversation
    /// (idle-warm-compaction D1), replacing what was kept; the next run of
    /// the conversation removes it.
    fn keep_last_request(&self, turn: &Turn<'_>, state: &RunState, last: LastRequest) {
        let Some(conversation) = &state.conversation_ref else {
            return;
        };
        tracing::debug!(
            agent = %turn.agent.id,
            run_id = %turn.run_id,
            conversation = %conversation.id,
            "keeping the conversation's last request"
        );
        self.last_requests.put(conversation.id, last);
    }

    fn finish(
        &self,
        agent: &AgentSpec,
        run_id: RunId,
        state: RunState,
        result: RunResult,
    ) -> RunOutcome {
        let source = state.source.map(CredentialSource::as_str);
        if result.is_success() {
            tracing::info!(
                agent = %agent.id,
                %run_id,
                model_calls = state.model_calls,
                context_lost = state.context_lost,
                credential_source = source,
                images_sent = state.images_sent,
                "run finished"
            );
        } else {
            tracing::warn!(
                agent = %agent.id,
                %run_id,
                model_calls = state.model_calls,
                context_lost = state.context_lost,
                credential_source = source,
                images_sent = state.images_sent,
                result = ?result,
                "run failed"
            );
        }
        RunOutcome {
            result,
            conversation_id: state.conversation,
            context_lost: state.context_lost,
            model_calls: state.model_calls,
            credential_source: state.source,
        }
    }

    /// The agent's own data. Fails with [`StoreError::NotFound`] if the
    /// agent is not (or no longer) registered in its tenant.
    async fn agent_store(&self, agent: &AgentSpec) -> Result<AgentStore, StoreError> {
        self.store.tenant(agent.tenant_id).agent(agent.key).await
    }

    /// Stores `images` in the agent's image table (design D4). Returns the
    /// images that were stored (in order) and the names of those that could
    /// not be; failures are logged without any image content.
    async fn store_images(
        &self,
        agent: &AgentSpec,
        run_id: RunId,
        images: Vec<InputImage>,
    ) -> (Vec<InputImage>, Vec<String>) {
        let store = match self.agent_store(agent).await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(agent = %agent.id, %run_id, error = %e, images = images.len(), "cannot store message images");
                return (Vec::new(), images.into_iter().map(|i| i.name).collect());
            }
        };
        let mut stored = Vec::with_capacity(images.len());
        let mut failed = Vec::new();
        for image in images {
            let new = NewImage {
                sha256: &image.sha256,
                media_type: &image.media_type,
                width: image.width,
                height: image.height,
                data: &image.data,
            };
            match store.put_image(&new).await {
                Ok(()) => stored.push(image),
                Err(e) => {
                    tracing::warn!(
                        agent = %agent.id,
                        %run_id,
                        sha256 = %image.sha256,
                        bytes = image.data.len(),
                        error = %e,
                        "cannot store message image"
                    );
                    failed.push(image.name);
                }
            }
        }
        (stored, failed)
    }

    /// Loads the images `wanted` that are not in `cache` yet (nor known to
    /// be missing) from the agent's store. A store failure is logged and
    /// leaves them missing for this call; they are retried on the next one.
    async fn load_images(&self, turn: &Turn<'_>, wanted: &[String], cache: &mut ImageCache) {
        let todo: Vec<String> = wanted
            .iter()
            .filter(|s| !cache.loaded.contains_key(*s) && !cache.missing.contains(*s))
            .cloned()
            .collect();
        if todo.is_empty() {
            return;
        }
        let found = match self.agent_store(turn.agent).await {
            Ok(store) => store.get_images(&todo).await,
            Err(e) => Err(e),
        };
        match found {
            Ok(mut found) => {
                for sha in todo {
                    match found.remove(&sha) {
                        Some(img) => {
                            cache.loaded.insert(sha, (img.media_type, img.data));
                        }
                        None => {
                            tracing::warn!(agent = %turn.agent.id, run_id = %turn.run_id, sha256 = %sha, "referenced image is not stored; sending a placeholder");
                            cache.missing.insert(sha);
                        }
                    }
                }
            }
            Err(e) => {
                tracing::warn!(agent = %turn.agent.id, run_id = %turn.run_id, error = %e, "cannot load message images; sending placeholders");
            }
        }
    }

    /// The request `messages` for `history`: with `summary`, the summary
    /// text merged into the first user turn of the messages after it
    /// (compaction-platform-summary D5); then the stored image references
    /// are expanded (agent-image-input D5) —
    /// only those after the summary exist. The expanded messages only live
    /// in this request.
    ///
    /// Also returns the summary text merged into the messages, if any (for
    /// the trace's request sizes).
    async fn request_messages(
        &self,
        turn: &Turn<'_>,
        history: &[StoredMessage],
        summary: Option<&CompactionRecord>,
        images: &mut ImageCache,
    ) -> (Vec<Value>, Option<String>) {
        let vision = supports_image_input(&turn.model);
        let (mut messages, merged) =
            request_history_with_summary(summary, history, turn.history_runs);
        let max_images = self.limits.image_history_max;
        let wanted = wanted_images(&messages, vision, max_images);
        self.load_images(turn, &wanted, images).await;
        hydrate_images(&mut messages, &images.loaded, vision, max_images);
        (messages, merged)
    }

    /// The compaction a run of `conversation` starts from when compaction
    /// is on; `None` otherwise. The newest usable summary, except an idle
    /// summary whose request started less than `idle_apply_after_secs` ago:
    /// the conversation's prefix is still cached then, so the summary
    /// before it (or the full history) is sent (idle-warm-compaction D4).
    /// A store failure is logged and the full history is sent.
    async fn usable_compaction(
        &self,
        turn: &Turn<'_>,
        conversation: ConversationId,
    ) -> Option<CompactionRecord> {
        let config = self.compaction.as_ref()?;
        let apply_after = Duration::from_secs(config.idle_apply_after_secs);
        let found = match self.agent_store(turn.agent).await {
            Ok(store) => {
                store
                    .usable_compaction_for_run(conversation, apply_after)
                    .await
            }
            Err(e) => Err(e),
        };
        found.unwrap_or_else(|e| {
            tracing::warn!(
                agent = %turn.agent.id,
                run_id = %turn.run_id,
                %conversation,
                error = %e,
                "cannot load the conversation summary; sending the full history"
            );
            None
        })
    }

    async fn history(
        &self,
        agent: &AgentSpec,
        conversation: ConversationId,
    ) -> Result<Vec<StoredMessage>, StoreError> {
        self.agent_store(agent)
            .await?
            .conversation_messages(conversation)
            .await
    }

    async fn repair_interrupted(
        &self,
        agent: &AgentSpec,
        conversation: ConversationId,
    ) -> Result<(), StoreError> {
        let history = self
            .agent_store(agent)
            .await?
            .conversation_messages(conversation)
            .await?;
        if let Some(fix) = interrupted_repair(&history) {
            self.agent_store(agent)
                .await?
                .append_message(conversation, MessageRole::User, &fix)
                .await?;
        }
        Ok(())
    }

    async fn resolve_conversation(
        &self,
        agent: &AgentSpec,
        target: &ConversationTarget,
    ) -> Result<Conversation, StoreError> {
        match target {
            ConversationTarget::Continue {
                channel_kind,
                conversation_key,
            } => {
                self.agent_store(agent)
                    .await?
                    .get_or_create_conversation(channel_kind, conversation_key)
                    .await
            }
            ConversationTarget::New {
                channel_kind,
                conversation_key,
            } => {
                self.fresh_conversation(agent, channel_kind, conversation_key)
                    .await
            }
        }
    }

    /// Supersedes the active conversation for the key (if any) and creates a
    /// new one.
    async fn fresh_conversation(
        &self,
        agent: &AgentSpec,
        channel_kind: &str,
        conversation_key: &str,
    ) -> Result<Conversation, StoreError> {
        if let Some(active) = self
            .agent_store(agent)
            .await?
            .active_conversation(channel_kind, conversation_key)
            .await?
        {
            self.agent_store(agent)
                .await?
                .supersede_conversation(active.id)
                .await?;
        }
        self.agent_store(agent)
            .await?
            .create_conversation(channel_kind, conversation_key)
            .await
    }

    async fn append(
        &self,
        agent: &AgentSpec,
        conversation: ConversationId,
        history: &mut Vec<StoredMessage>,
        role: MessageRole,
        content: Value,
    ) -> Result<(), StoreError> {
        let seq = self
            .agent_store(agent)
            .await?
            .append_message(conversation, role, &content)
            .await?;
        history.push(StoredMessage { seq, role, content });
        Ok(())
    }

    /// Resolves the conversation, repairs and loads its history, appends the
    /// user message and runs the turns; on `ContextTooLong` retries once in
    /// a new conversation with only the user message.
    async fn drive(
        &self,
        turn: &Turn<'_>,
        target: ConversationTarget,
        user: Value,
        state: &mut RunState,
    ) -> RunResult {
        let agent = turn.agent;
        let conversation = match self.resolve_conversation(agent, &target).await {
            Ok(c) => c,
            Err(e) => return internal("cannot open conversation", e),
        };
        state.conversation = Some(conversation.id);
        state.conversation_ref = Some(conversation.clone());
        // A new run makes the kept request stale and cancels the pending
        // idle compaction (idle-warm-compaction D1, D3).
        self.last_requests.take(conversation.id);
        if self.idle_timers.cancel(conversation.id) {
            tracing::debug!(
                agent = %agent.id,
                run_id = %turn.run_id,
                conversation = %conversation.id,
                "idle compaction cancelled by a new run"
            );
        }

        let mut history = match self.history(agent, conversation.id).await {
            Ok(h) => h,
            Err(e) => return internal("cannot load history", e),
        };
        if let Some(fix) = interrupted_repair(&history) {
            tracing::info!(agent = %agent.id, run_id = %turn.run_id, "answering tool calls of an interrupted run");
            if let Err(e) = self
                .append(agent, conversation.id, &mut history, MessageRole::User, fix)
                .await
            {
                return internal("cannot repair history", e);
            }
        }
        if let Err(e) = self
            .append(
                agent,
                conversation.id,
                &mut history,
                MessageRole::User,
                user.clone(),
            )
            .await
        {
            return internal("cannot store user message", e);
        }

        let result = self.turns(turn, conversation.id, history, state).await;
        let detail = match &result {
            RunResult::ProviderError(ProviderError::ContextTooLong(detail)) => detail,
            RunResult::ProviderError(ProviderError::InvalidRequest(detail))
                if history_rejected(detail) =>
            {
                detail
            }
            _ => return result,
        };
        tracing::warn!(
            agent = %agent.id,
            run_id = %turn.run_id,
            conversation = %conversation.id,
            detail = %detail,
            "conversation history cannot be used (too long or rejected by the provider); \
             continuing in a new conversation"
        );
        let fresh = match self
            .fresh_conversation(
                agent,
                &conversation.channel_kind,
                &conversation.conversation_key,
            )
            .await
        {
            Ok(c) => c,
            Err(e) => return internal("cannot start a new conversation", e),
        };
        state.conversation = Some(fresh.id);
        state.conversation_ref = Some(fresh.clone());
        state.context_lost = true;
        let mut history = Vec::new();
        if let Err(e) = self
            .append(agent, fresh.id, &mut history, MessageRole::User, user)
            .await
        {
            return internal("cannot store user message", e);
        }
        self.turns(turn, fresh.id, history, state).await
    }

    /// The model / tool loop proper.
    async fn turns(
        &self,
        turn: &Turn<'_>,
        conversation: ConversationId,
        mut history: Vec<StoredMessage>,
        state: &mut RunState,
    ) -> RunResult {
        let agent = turn.agent;
        // Text of the latest response of this conversation attempt, handed
        // back when the quota stops the run.
        let mut last_text = String::new();
        let mut images = ImageCache::default();
        // The summary that replaces the older messages, if any
        // (compaction-platform-summary D5). It is plain text, so the
        // provider has no reason to reject it and it is kept for the run.
        let summary = self.usable_compaction(turn, conversation).await;
        loop {
            if state.model_calls >= self.limits.max_model_calls {
                return RunResult::StepLimit {
                    model_calls: state.model_calls,
                };
            }
            // The quota only limits spending of platform credentials.
            if turn.source == CredentialSource::Platform && !self.budget.allows(agent).await {
                tracing::info!(
                    agent = %agent.id,
                    tenant = %agent.tenant_id,
                    run_id = %turn.run_id,
                    model_calls = state.model_calls,
                    "tenant quota exhausted; not calling the model"
                );
                turn.trace(|| {
                    TraceEvent::QuotaStop(QuotaStopEvent {
                        after_model_calls: state.model_calls,
                    })
                });
                return RunResult::QuotaExhausted { text: last_text };
            }
            let (messages, merged_summary) = self
                .request_messages(turn, &history, summary.as_ref(), &mut images)
                .await;
            let mut req = MessagesRequest::new(turn.model.clone())
                .system(turn.system.clone())
                .tools(turn.tools.clone())
                .messages(messages)
                .max_tokens(self.limits.max_tokens)
                .effort(effort_str(turn.effort));
            if !state.context_editing_rejected
                && supports_context_editing(turn.provider.kind())
                && let Some(editing) = self.context_editing
            {
                req = req.context_editing(editing);
            }
            state.model_calls += 1;
            turn.emit(RunEvent::ModelCall {
                n: state.model_calls,
            });
            let call = CallTrace::start(turn, &req, merged_summary.as_deref());
            let mut call_started = tokio::time::Instant::now();
            let mut outcome = turn.provider.create(&req).await;
            call.finish(turn, state.model_calls, &outcome, false);
            self.meter(turn, conversation, &req.model, &outcome.attempts)
                .await;
            if req.context_editing.is_some()
                && let Err(ProviderError::InvalidRequest(detail)) = &outcome.result
                && context_editing_rejected(detail)
            {
                // Retry this call once without context editing; the rest
                // of the run does without it too (context-editing Risks).
                tracing::warn!(
                    agent = %agent.id,
                    run_id = %turn.run_id,
                    detail = %detail,
                    "the provider rejected context editing; retrying without it"
                );
                state.context_editing_rejected = true;
                req.context_editing = None;
                // The retry counts as a model call (not reported as progress).
                state.model_calls += 1;
                let call = CallTrace::start(turn, &req, merged_summary.as_deref());
                call_started = tokio::time::Instant::now();
                outcome = turn.provider.create(&req).await;
                call.finish(turn, state.model_calls, &outcome, true);
                self.meter(turn, conversation, &req.model, &outcome.attempts)
                    .await;
            }
            self.track_key_status(turn, state, &outcome).await;
            let response = match outcome.result {
                Ok(r) => r,
                Err(e) => return RunResult::ProviderError(e),
            };
            state.last_prompt_tokens = prompt_tokens(&response.usage);
            log_applied_edits(turn, &response.applied_edits);

            last_text = response.text();
            let content = Value::Array(response.content.clone());
            let uses = tool_uses(&content);
            if !response.content.is_empty()
                && let Err(e) = self
                    .append(
                        agent,
                        conversation,
                        &mut history,
                        MessageRole::Assistant,
                        content,
                    )
                    .await
            {
                return internal("cannot store assistant message", e);
            }

            match &response.stop_reason {
                StopReason::ToolUse if !uses.is_empty() => {
                    if !last_text.trim().is_empty() {
                        turn.emit(RunEvent::Narration {
                            text: last_text.trim().to_owned(),
                        });
                    }
                    let (results, fatal) = self
                        .run_tools(turn, conversation, &uses, state.model_calls)
                        .await;
                    if let Err(e) = self
                        .append(
                            agent,
                            conversation,
                            &mut history,
                            MessageRole::User,
                            Value::Array(results),
                        )
                        .await
                    {
                        return internal("cannot store tool results", e);
                    }
                    if let Some(err) = fatal {
                        return RunResult::SandboxUnavailable(err.to_string());
                    }
                }
                StopReason::PauseTurn if uses.is_empty() => {
                    // The model paused a long turn; send it back to continue.
                }
                stop => {
                    // The request a cached summary request repeats
                    // (idle-warm-compaction D1). A reply with a tool call
                    // is not kept: its unanswered call cannot be followed
                    // by a summary instruction.
                    if uses.is_empty() && !response.content.is_empty() {
                        state.last_request = Some(LastRequest {
                            request: req,
                            reply: response.content.clone(),
                            started_at: call_started,
                        });
                    }
                    return self
                        .finish_turn(turn, conversation, &mut history, &response, &uses, stop)
                        .await;
                }
            }
        }
    }

    /// Ends the run on a response whose tool calls (if any) are not executed.
    async fn finish_turn(
        &self,
        turn: &Turn<'_>,
        conversation: ConversationId,
        history: &mut Vec<StoredMessage>,
        response: &MessagesResponse,
        uses: &[ToolUse],
        stop: &StopReason,
    ) -> RunResult {
        if !uses.is_empty() {
            let note = if *stop == StopReason::MaxTokens {
                NOT_EXECUTED_TRUNCATED
            } else {
                NOT_EXECUTED
            };
            if let Err(e) = self
                .append(
                    turn.agent,
                    conversation,
                    history,
                    MessageRole::User,
                    error_results(uses, note),
                )
                .await
            {
                return internal("cannot store tool results", e);
            }
        }
        let text = response.text();
        match stop {
            StopReason::Refusal => RunResult::Refused { text },
            StopReason::MaxTokens => RunResult::Reply {
                text,
                incomplete: true,
            },
            StopReason::EndTurn | StopReason::StopSequence | StopReason::ToolUse => {
                if text.trim().is_empty() {
                    RunResult::EmptyReply
                } else {
                    RunResult::Reply {
                        text,
                        incomplete: false,
                    }
                }
            }
            other => {
                tracing::warn!(
                    agent = %turn.agent.id,
                    run_id = %turn.run_id,
                    stop_reason = other.as_str(),
                    "unexpected stop reason; treating the reply as incomplete"
                );
                RunResult::Reply {
                    text,
                    incomplete: true,
                }
            }
        }
    }

    /// Runs the tool calls of one response: sandbox tools one after another
    /// in block order, platform tools concurrently (and concurrently with the
    /// sandbox sequence). Returns one `tool_result` block per call in block
    /// order, plus the sandbox failure that aborts the run, if any (calls it
    /// prevented are answered with an error).
    async fn run_tools(
        &self,
        turn: &Turn<'_>,
        conversation: ConversationId,
        uses: &[ToolUse],
        n: u32,
    ) -> (Vec<Value>, Option<SandboxError>) {
        let ctx = ToolContext {
            agent: turn.agent,
            run_id: turn.run_id,
            conversation_id: Some(conversation.0),
            sandbox: turn.sandbox,
            max_result_bytes: self.limits.tool_result_max_bytes,
        };
        let mut outputs: Vec<Option<ToolOutput>> = vec![None; uses.len()];
        // Wall time of each executed call, for the trace.
        let mut elapsed = vec![Duration::ZERO; uses.len()];
        let mut sandboxed = Vec::new();
        let mut platform = Vec::new();
        for (i, call) in uses.iter().enumerate() {
            match turn.registry.get(&call.name) {
                None => {
                    tracing::warn!(agent = %turn.agent.id, run_id = %turn.run_id, tool = %call.name, "model called a tool that is not offered");
                    started(turn, call);
                    outputs[i] = Some(unknown_tool(turn.registry, &call.name));
                    finished(turn, call, false);
                }
                Some(_) if !call.input.is_object() => {
                    started(turn, call);
                    outputs[i] = Some(ToolOutput::error(format!(
                        "invalid input for tool {}: expected a JSON object",
                        call.name
                    )));
                    finished(turn, call, false);
                }
                Some(tool) if tool.uses_sandbox() => sandboxed.push((i, tool.clone())),
                Some(tool) => platform.push((i, tool.clone())),
            }
        }

        let ctx = &ctx;
        let sequence = async {
            let mut done = Vec::new();
            for (i, tool) in sandboxed {
                started(turn, &uses[i]);
                let begun = Instant::now();
                let result = call_guarded(&*tool, ctx, &uses[i]).await;
                let took = begun.elapsed();
                finished(turn, &uses[i], succeeded(&result));
                let stop = result.is_err();
                done.push((i, result, took));
                if stop {
                    break;
                }
            }
            done
        };
        let concurrent =
            futures::future::join_all(platform.into_iter().map(|(i, tool)| async move {
                started(turn, &uses[i]);
                let begun = Instant::now();
                let result = call_guarded(&*tool, ctx, &uses[i]).await;
                let took = begun.elapsed();
                finished(turn, &uses[i], succeeded(&result));
                (i, result, took)
            }));
        let (seq_done, par_done) = tokio::join!(sequence, concurrent);

        let mut fatal = None;
        for (i, result, took) in seq_done.into_iter().chain(par_done) {
            elapsed[i] = took;
            outputs[i] = Some(match result {
                Ok(out) => out,
                Err(ToolFatal::Sandbox(e)) => {
                    let out = ToolOutput::error(format!("execution environment unavailable: {e}"));
                    fatal.get_or_insert(e);
                    out
                }
            });
        }
        let results = uses
            .iter()
            .zip(outputs)
            .zip(elapsed)
            .map(|((call, out), took)| {
                let mut out = out.unwrap_or_else(|| {
                    // Skipped after a sandbox failure: still reported, as failed.
                    started(turn, call);
                    finished(turn, call, false);
                    ToolOutput::error("not executed: the execution environment is unavailable")
                });
                let cut = out.content.len() > self.limits.tool_result_max_bytes;
                truncate_content(&mut out.content, self.limits.tool_result_max_bytes);
                // Sizes and flags only, never the output (run-cost-trace D4).
                turn.trace(|| {
                    TraceEvent::Tool(ToolEvent {
                        n,
                        name: call.name.clone(),
                        category: category_str(turn.registry.category(&call.name)).to_owned(),
                        ms: millis(took),
                        ok: !out.is_error,
                        input_excerpt: input_excerpt(&call.input),
                        result_bytes: out.content.len() as u64,
                        truncated: cut || out.content.contains(TRUNCATION_NOTE),
                    })
                });
                tracing::debug!(
                    agent = %turn.agent.id,
                    run_id = %turn.run_id,
                    tool = %call.name,
                    is_error = out.is_error,
                    bytes = out.content.len(),
                    "tool call finished"
                );
                tool_result_block(&call.id, &out)
            })
            .collect();
        (results, fatal)
    }

    /// Keeps the tenant key's status in step with what the provider says
    /// (design D6, D7): an authentication or account-quota failure marks the
    /// key invalid (there is no retry and no fallback to platform
    /// credentials), a later successful call with the same key version marks
    /// it valid again. Writes only when the status changes.
    async fn track_key_status(
        &self,
        turn: &Turn<'_>,
        state: &mut RunState,
        outcome: &CreateOutcome,
    ) {
        let Some(key) = state.key.as_mut() else {
            return;
        };
        let call = match &outcome.result {
            Ok(_) => KeyCallOutcome::Succeeded,
            Err(ProviderError::Auth(_)) => KeyCallOutcome::AuthFailed,
            Err(ProviderError::QuotaExhausted(_)) => KeyCallOutcome::QuotaExhausted,
            Err(_) => KeyCallOutcome::OtherFailure,
        };
        let Some((status, reason)) = agents_store::key_status_after(key.marked_invalid, call)
        else {
            return;
        };
        key.marked_invalid = status == KeyStatus::Invalid;
        let store = self.store.tenant(turn.agent.tenant_id);
        match store
            .set_model_key_status(key.provider, key.version, status, reason)
            .await
        {
            Ok(_) => tracing::info!(
                agent = %turn.agent.id,
                run_id = %turn.run_id,
                key_provider = key.provider.as_str(),
                key_version = key.version,
                status = status.as_str(),
                "tenant model key status updated"
            ),
            Err(e) => tracing::warn!(
                agent = %turn.agent.id,
                run_id = %turn.run_id,
                key_provider = key.provider.as_str(),
                error = %e,
                "cannot update the tenant model key status"
            ),
        }
    }

    /// Records one `turn` usage row per provider attempt of a call of this
    /// run (see [`crate::metering::Meter::record`]; tenant-key calls cost 0,
    /// platform-fixed-model D4).
    async fn meter(
        &self,
        turn: &Turn<'_>,
        conversation: ConversationId,
        model: &str,
        attempts: &[Usage],
    ) {
        crate::metering::Meter {
            store: &self.store,
            pricing: &self.pricing,
            budget: &*self.budget,
            agent: turn.agent,
            run_id: turn.run_id,
            conversation,
            provider: turn.provider.kind(),
            source: turn.source,
        }
        .record(model, attempts, CallKind::Turn)
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::{context_editing_rejected, history_rejected};

    #[test]
    fn context_editing_rejection_is_recognised_narrowly() {
        for m in [
            "context_management: Extra inputs are not permitted",
            "Unexpected value(s) `context-management-2025-06-27` for the `anthropic-beta` header",
            "context_management.edits.1.clear_tool_uses_20250919: unknown edit type",
            "clear_thinking_20251015 must be the first edit",
        ] {
            assert!(context_editing_rejected(m), "{m}");
        }
        for m in [
            "max_tokens: must be at most 128000",
            "messages.3.content.0: Invalid `signature` in `thinking` block",
            "messages.5: `tool_use` ids were found without `tool_result` blocks immediately after",
        ] {
            assert!(!context_editing_rejected(m), "{m}");
        }
    }

    #[test]
    fn history_rejection_is_recognised_narrowly() {
        for m in [
            "messages.3.content.0: Invalid `signature` in `thinking` block",
            "invalid signature for thinking block",
            "messages.5: `tool_use` ids were found without `tool_result` blocks immediately after",
            "the conversation has an invalid history",
        ] {
            assert!(history_rejected(m), "{m}");
        }
        for m in [
            "max_tokens: must be at most 128000",
            "model: unknown model claude-x",
            "tools.0.name: String should match pattern",
        ] {
            assert!(!history_rejected(m), "{m}");
        }
    }

    /// agent-image-input 4.1 / 4.2 at the runner level.
    mod images {
        use std::sync::Arc;

        use agents_core::config::{PricingEntry, ProviderKind};
        use agents_core::sandbox::ToolSandbox;
        use agents_core::testing::agent_spec;
        use agents_core::testing_tool_sandbox::FakeToolSandbox;
        use agents_core::{AgentSpec, RunId};
        use agents_store::Store;
        use agents_store::testing::TestTenantExt as _;
        use base64::Engine as _;
        use base64::engine::general_purpose::STANDARD;
        use serde_json::{Value, json};

        use crate::testing::{FakeProvider, text_response};
        use crate::{
            AgentLoop, ConversationTarget, InputImage, LoopLimits, MessageContext, Pricing,
            RunInput,
        };

        const MODEL: &str = "claude-opus-5-5";
        const BYTES: &[u8] = b"\x89PNG fake image bytes";

        struct H {
            dir: tempfile::TempDir,
            store: Store,
            provider: FakeProvider,
            agent: AgentSpec,
        }

        impl H {
            async fn new() -> Self {
                let dir = tempfile::tempdir().unwrap();
                let store = Store::open(dir.path().join("a.db")).await.unwrap();
                let mut agent = agent_spec("alpha");
                agent.model = MODEL.into();
                agents_store::testing::register_test_agents(&store, std::slice::from_ref(&agent))
                    .await
                    .unwrap();
                Self {
                    dir,
                    store,
                    provider: FakeProvider::new(),
                    agent,
                }
            }

            fn agent_loop(&self) -> AgentLoop {
                let pricing = Pricing::new(vec![PricingEntry {
                    provider: ProviderKind::Anthropic,
                    model: MODEL.into(),
                    input_per_mtok_micros: 1,
                    output_per_mtok_micros: 1,
                    cache_write_per_mtok_micros: 1,
                    cache_read_per_mtok_micros: 1,
                }]);
                AgentLoop::new(
                    Arc::new(self.provider.clone()),
                    self.store.clone(),
                    pricing,
                    LoopLimits::default(),
                )
            }

            fn input(&self, text: &str, images: Vec<InputImage>) -> RunInput<'_> {
                RunInput {
                    agent: &self.agent,
                    run_id: RunId::new(),
                    conversation: ConversationTarget::Continue {
                        channel_kind: "discord".into(),
                        conversation_key: "t1".into(),
                    },
                    user_text: text.into(),
                    context: MessageContext {
                        images,
                        ..Default::default()
                    },
                    tools: vec![],
                    sandbox: Arc::new(FakeToolSandbox::new()) as Arc<dyn ToolSandbox>,
                    observer: None,
                    skills: Vec::new(),
                    trace: None,
                }
            }

            async fn sql(&self, statement: &'static str) {
                let url = format!("sqlite://{}", self.dir.path().join("a.db").display());
                let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
                sqlx::query(statement).execute(&pool).await.unwrap();
                pool.close().await;
            }
        }

        fn photo() -> InputImage {
            InputImage {
                media_type: "image/png".into(),
                data: BYTES.to_vec(),
                sha256: "aa11".into(),
                width: 10,
                height: 20,
                name: "photo.png".into(),
                path: "/workspace/inbox/m1/photo.png".into(),
            }
        }

        fn user_blocks(req: &agents_model::MessagesRequest) -> Vec<Value> {
            let last = req.messages.last().unwrap();
            assert_eq!(last["role"], "user");
            last["content"].as_array().unwrap().clone()
        }

        #[tokio::test]
        async fn first_request_has_the_image_and_history_only_a_reference() {
            let h = H::new().await;
            h.provider.push_response(text_response("a cat"));
            let out = h
                .agent_loop()
                .run(h.input("what is this", vec![photo()]))
                .await;
            assert!(out.result.is_success(), "{:?}", out.result);

            let reqs = h.provider.requests();
            assert_eq!(reqs.len(), 1);
            let blocks = user_blocks(&reqs[0]);
            assert_eq!(blocks.len(), 3);
            assert_eq!(
                blocks[1],
                json!({"type": "image", "source": {
                    "type": "base64", "media_type": "image/png", "data": STANDARD.encode(BYTES),
                }})
            );
            assert_eq!(blocks[2], json!({"type": "text", "text": "what is this"}));

            let history = h
                .store
                .conversation_messages(&h.agent.id, out.conversation_id.unwrap())
                .await
                .unwrap();
            let stored = serde_json::to_string(&history[0].content).unwrap();
            assert_eq!(
                history[0].content[1],
                json!({"type": "platform_image", "sha256": "aa11", "media_type": "image/png",
                       "name": "photo.png", "path": "/workspace/inbox/m1/photo.png"})
            );
            assert!(!stored.contains("base64"), "{stored}");
            assert!(!stored.contains(&STANDARD.encode(BYTES)), "{stored}");

            // A follow-up text-only run still sends the image.
            h.provider.push_response(text_response("still a cat"));
            let out = h.agent_loop().run(h.input("and now?", vec![])).await;
            assert!(out.result.is_success(), "{:?}", out.result);
            let req = &h.provider.requests()[1];
            let s = serde_json::to_string(&req.messages).unwrap();
            assert!(s.contains(&STANDARD.encode(BYTES)), "{s}");
            assert!(!s.contains("platform_image"), "{s}");
        }

        #[tokio::test]
        async fn an_image_that_cannot_be_stored_becomes_a_note() {
            let h = H::new().await;
            h.sql(
                "CREATE TRIGGER no_images BEFORE INSERT ON message_images \
                 BEGIN SELECT RAISE(ABORT, 'disk full'); END",
            )
            .await;
            h.provider.push_response(text_response("ok"));
            let out = h
                .agent_loop()
                .run(h.input("what is this", vec![photo()]))
                .await;
            assert!(out.result.is_success(), "{:?}", out.result);

            let blocks = user_blocks(&h.provider.requests()[0]);
            assert_eq!(blocks.len(), 2, "{blocks:?}");
            assert_eq!(
                blocks[1]["text"],
                "what is this\n\n[Not shown to you: photo.png — could not be processed. Tell \
the user if it matters.]"
            );
            let history = h
                .store
                .conversation_messages(&h.agent.id, out.conversation_id.unwrap())
                .await
                .unwrap();
            let stored = serde_json::to_string(&history[0].content).unwrap();
            assert!(!stored.contains("platform_image"), "{stored}");
        }

        #[tokio::test]
        async fn a_reference_missing_from_the_store_is_a_placeholder() {
            let h = H::new().await;
            h.provider.push_response(text_response("a cat"));
            h.agent_loop()
                .run(h.input("what is this", vec![photo()]))
                .await;
            h.sql("DELETE FROM message_images").await;
            h.provider.push_response(text_response("gone"));
            let out = h.agent_loop().run(h.input("again?", vec![])).await;
            assert!(out.result.is_success(), "{:?}", out.result);
            let s = serde_json::to_string(&h.provider.requests()[1].messages).unwrap();
            assert!(
                s.contains("[image omitted: photo.png — saved at /workspace/inbox/m1/photo.png]"),
                "{s}"
            );
            assert!(!s.contains("\"image\""), "{s}");
        }
    }
}
