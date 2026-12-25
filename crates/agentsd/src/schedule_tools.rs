//! The agents' schedule tools (agent-schedules design D4).
//!
//! Runs started by a channel message get three platform tools:
//!
//! - `schedule_list`: the agent's own schedules and pending proposals
//!   (read-only);
//! - `schedule_pause`: pauses one of the agent's schedules right away;
//! - `schedule_propose`: proposes creating, changing, deleting or resuming
//!   a schedule. Nothing changes until a workspace admin approves it.
//!
//! Who asked and where the proposal goes back to ([`ChatOrigin`]) are taken
//! from the message that started the run, never from the model: the tool
//! inputs have no field for them, and a direct-message destination always
//! means the requester. The agent is the one the run belongs to
//! ([`ToolContext::agent`]); schedules of other agents and tenants are
//! "not found". Every failure the model can act on (invalid cron, limit,
//! unknown id, nothing to change) comes back as an `is_error` tool result.
//!
//! Scheduled runs never get these tools, nor do agents whose "help manage
//! schedules" setting is off; [`crate::runner::AgentRunner::tools_for`]
//! decides.

use std::fmt::Write as _;
use std::sync::Arc;

use agents_core::channel::InboundRoute;
use agents_core::tool::{Tool, ToolCategory, ToolContext, ToolFatal, ToolOutput};
use agents_core::{AgentSpec, TenantId};
use agents_scheduler::{
    Actor, MAX_SCHEDULES_PER_AGENT, PROPOSAL_LIFETIME, ScheduleChange, ScheduleChanges,
    ScheduleDelivery, ScheduleDraftInput, ScheduleError, ScheduleInfo, ScheduleService,
    ScheduleStatus, Scheduler,
};
use agents_store::{ProposalKind, ProposalOrigin, ScheduleProposal};
use async_trait::async_trait;
use chrono::{DateTime, TimeZone, Utc};
use serde::Deserialize;
use serde_json::{Value, json};

/// Name of the tool listing the agent's schedules.
pub const SCHEDULE_LIST: &str = "schedule_list";
/// Name of the tool pausing one of the agent's schedules.
pub const SCHEDULE_PAUSE: &str = "schedule_pause";
/// Name of the tool proposing a schedule change.
pub const SCHEDULE_PROPOSE: &str = "schedule_propose";
/// Every schedule tool, in the order they are offered.
pub const SCHEDULE_TOOL_NAMES: [&str; 3] = [SCHEDULE_LIST, SCHEDULE_PAUSE, SCHEDULE_PROPOSE];

/// Time zone of a proposed schedule when the model gives none and the
/// change is built without the workspace's (see [`ProposeTool::call`]).
pub const DEFAULT_TIMEZONE: &str = "UTC";
/// Characters of a prompt shown in summaries.
const PROMPT_EXCERPT_CHARS: usize = 120;
/// Shown to the model when the store fails (details are logged).
const INTERNAL_ERROR: &str = "internal error; try again later";

/// Who started a chat run and where, as known to the platform (the
/// triggering message), never as claimed by the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatOrigin {
    /// Channel user id of the message's author (a Discord user id, or
    /// `line:<LINE user id>` in a LINE group): the requester of the run's
    /// proposals, the one whose membership the skill change tools check,
    /// and the only allowed recipient of a direct-message destination.
    pub requester: String,
    /// Adapter kind, e.g. `discord`.
    pub channel_kind: String,
    /// Guild (server) id, when the adapter reports it.
    pub guild_id: Option<String>,
    /// The bound channel the message was sent in.
    pub channel_id: String,
    /// The conversation (Discord thread) the message was sent in; proposal
    /// cards and decisions are posted there.
    pub thread_id: String,
    /// How the message was routed. For [`InboundRoute::OwnerDirect`] (a
    /// direct message from an owner), `channel_id` and `thread_id` are the
    /// direct-message channel and `guild_id` is `None`: proposal cards and
    /// decisions go to the direct message, but that channel is never a
    /// delivery destination (a channel delivery must name a bound channel).
    pub route: InboundRoute,
    /// The author's display name on the channel, when it has one (kept as
    /// the actor name of skill revisions made in chat; skill-direct-apply
    /// D3).
    pub requester_name: Option<String>,
    /// The start of the triggering message's text (at most
    /// [`agents_store::MAX_SKILL_SOURCE_EXCERPT_CHARS`] characters), kept
    /// with skill revisions made in chat so members see what was asked.
    pub source_excerpt: Option<String>,
}

impl ChatOrigin {
    /// Whether the run was started by a direct message (an owner's, or a
    /// console member's).
    pub fn is_direct(&self) -> bool {
        self.route.is_direct()
    }

    fn proposal_origin(&self) -> ProposalOrigin {
        ProposalOrigin {
            guild_id: self.guild_id.clone(),
            channel_id: Some(self.channel_id.clone()),
            thread_id: Some(self.thread_id.clone()),
            channel_kind: Some(self.channel_kind.clone()),
        }
    }
}

/// Called after an agent created a proposal, so the channel side can post
/// the proposal card (with the approve / reject buttons) in the proposal's
/// thread and remember its message id
/// ([`ScheduleService::set_proposal_card`]). Failures are the
/// implementation's to log; the proposal exists either way (admins can
/// still decide it in the console).
#[async_trait]
pub trait ProposalCards: Send + Sync {
    async fn proposal_created(&self, agent: &AgentSpec, proposal: &ScheduleProposal);
}

/// [`ProposalCards`] that posts nothing (the proposal is only visible in
/// the console).
pub struct NoProposalCards;

#[async_trait]
impl ProposalCards for NoProposalCards {
    async fn proposal_created(&self, agent: &AgentSpec, proposal: &ScheduleProposal) {
        tracing::debug!(agent = %agent.id, proposal = %proposal.id, "no proposal card poster configured");
    }
}

/// What the schedule tools need: the scheduler (its per-tenant
/// [`ScheduleService`]) and where to announce new proposals.
#[derive(Clone)]
pub struct ScheduleTooling {
    scheduler: Scheduler,
    cards: Arc<dyn ProposalCards>,
}

impl ScheduleTooling {
    pub fn new(scheduler: Scheduler, cards: Arc<dyn ProposalCards>) -> Self {
        Self { scheduler, cards }
    }

    /// The three schedule tools of one chat run started by `origin`.
    pub fn tools(&self, origin: &ChatOrigin) -> Vec<Arc<dyn Tool>> {
        let shared = Arc::new(Shared {
            tooling: self.clone(),
            origin: origin.clone(),
        });
        vec![
            Arc::new(ListTool(shared.clone())),
            Arc::new(PauseTool(shared.clone())),
            Arc::new(ProposeTool(shared)),
        ]
    }
}

/// State shared by the three tools of one run.
struct Shared {
    tooling: ScheduleTooling,
    origin: ChatOrigin,
}

impl Shared {
    fn service(&self, tenant: TenantId) -> ScheduleService {
        self.tooling.scheduler.service(tenant)
    }

    fn actor(&self, ctx: &ToolContext<'_>) -> Actor {
        Actor::Agent {
            run_id: ctx.run_id.to_string(),
            requester: self.origin.requester.clone(),
        }
    }
}

/// The text of a schedule error for the model; store errors are logged and
/// hidden.
fn error_output(agent: &AgentSpec, e: ScheduleError) -> ToolOutput {
    match e {
        ScheduleError::Store(e) => {
            tracing::error!(agent = %agent.id, error = %e, "schedule tool failed");
            ToolOutput::error(INTERNAL_ERROR)
        }
        ScheduleError::NotFound => ToolOutput::error(
            "schedule not found: use schedule_list to see this agent's schedules and their ids",
        ),
        other => ToolOutput::error(other.to_string()),
    }
}

/// A channel delivery proposed in a direct message without naming a
/// channel bound to the agent.
fn direct_channel_required() -> ToolOutput {
    invalid(
        "this conversation is a direct message, not a channel: for delivery \"channel\" give `channel_id`, a channel bound to you; or use delivery \"direct_message\" to send results to the user you are talking to",
    )
}

fn invalid(msg: impl std::fmt::Display) -> ToolOutput {
    ToolOutput::error(format!("invalid arguments: {msg}"))
}

/// LINE cannot deliver scheduled results as direct messages (line-shared-oa
/// proposal: out of scope), so a schedule that would do so is refused when
/// proposed instead of failing at every run. In a LINE 1:1 chat the default
/// destination ("here") is such a direct message, so a bound LINE group or a
/// Discord channel must be named.
fn reject_line_direct_message(delivery: Option<&ScheduleDelivery>) -> Result<(), ToolOutput> {
    match delivery {
        Some(d) if d.is_direct_message() && d.adapter_kind() == agents_channel_line::KIND => {
            Err(invalid(
                "scheduled results cannot be sent as LINE direct messages; use delivery \"channel\" with the id of a LINE group (or Discord channel) bound to this agent",
            ))
        }
        // The console has no direct-message delivery either
        // (console-webchat D9): results go to a session.
        Some(d) if d.is_direct_message() && d.adapter_kind() == agents_channel_console::KIND => {
            Err(invalid(
                "scheduled results cannot be sent as console direct messages; use delivery \"channel\" (this session, or the id of another console session bound to this agent)",
            ))
        }
        _ => Ok(()),
    }
}

/// Cuts `text` to at most `max` bytes on a char boundary and says so.
fn truncate(text: String, max: usize) -> String {
    if text.len() <= max {
        return text;
    }
    let note = format!("\n[truncated: output exceeded {max} bytes]");
    let mut end = max.saturating_sub(note.len()).min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{note}", &text[..end])
}

/// `2026-11-02 09:00 (Asia/Taipei)`.
fn format_time<Z: TimeZone>(t: &DateTime<Z>, zone: &str) -> String
where
    Z::Offset: std::fmt::Display,
{
    format!("{} ({zone})", t.format("%Y-%m-%d %H:%M"))
}

fn format_utc(t: &DateTime<Utc>) -> String {
    format_time(t, "UTC")
}

fn excerpt(text: &str) -> String {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= PROMPT_EXCERPT_CHARS {
        one_line
    } else {
        let mut s: String = one_line.chars().take(PROMPT_EXCERPT_CHARS - 1).collect();
        s.push('…');
        s
    }
}

/// A destination as the model sees it.
fn describe_delivery(delivery: &ScheduleDelivery, requester: &str) -> String {
    match delivery {
        ScheduleDelivery::Channel { channel_id, .. } => format!("channel {channel_id}"),
        ScheduleDelivery::DirectMessage { user_id, .. } if user_id == requester => {
            "direct message to the requester (the user you are talking to)".to_owned()
        }
        ScheduleDelivery::DirectMessage { user_id, .. } => {
            format!("direct message to user {user_id}")
        }
    }
}

fn describe_stored(kind: &str, key: &str, requester: &str) -> String {
    describe_delivery(&ScheduleDelivery::from_stored(kind, key), requester)
}

fn format_schedule(out: &mut String, s: &ScheduleInfo, requester: &str) {
    let status = match s.status {
        ScheduleStatus::Active => "active",
        ScheduleStatus::Paused => "paused",
    };
    let _ = writeln!(
        out,
        "- id {id} [{status}] cron `{cron}` ({tz}); next run {next}; delivery: {dest}",
        id = s.id,
        cron = s.cron,
        tz = s.timezone,
        next = format_time(&s.next_run_at, &s.timezone),
        dest = describe_delivery(&s.delivery, requester),
    );
    let _ = writeln!(out, "  prompt: {}", excerpt(&s.prompt));
    if let Some(run) = &s.last_run {
        let mut line = format!(
            "  last run: {} at {}",
            run_status(run.status),
            format_utc(&run.started_at)
        );
        if let Some(agents_store::DeliveryStatus::Failed { error }) = &run.delivery {
            let _ = write!(line, " (delivery failed: {})", excerpt(error));
        }
        let _ = writeln!(out, "{line}");
    }
}

fn run_status(status: agents_store::RunStatus) -> &'static str {
    match status {
        agents_store::RunStatus::Running => "running",
        agents_store::RunStatus::Succeeded => "succeeded",
        agents_store::RunStatus::Failed => "failed",
        agents_store::RunStatus::Skipped => "skipped",
    }
}

/// One line describing what a proposal asks for.
fn proposal_summary(p: &ScheduleProposal, requester: &str) -> String {
    let target = p
        .target
        .map(|id| format!("schedule {id}"))
        .unwrap_or_default();
    match p.kind {
        ProposalKind::Create => match &p.payload.draft {
            Some(d) => format!(
                "create a schedule: cron `{}` ({}), delivery: {}, prompt: {}",
                d.cron,
                d.timezone,
                describe_stored(&d.channel_kind, &d.channel_key, requester),
                excerpt(&d.prompt)
            ),
            None => "create a schedule".to_owned(),
        },
        ProposalKind::Update => {
            let mut changes = Vec::new();
            if let (Some(d), Some(b)) = (&p.payload.draft, &p.payload.before) {
                let b = &b.settings;
                if d.cron != b.cron {
                    changes.push(format!("cron `{}` → `{}`", b.cron, d.cron));
                }
                if d.timezone != b.timezone {
                    changes.push(format!("time zone {} → {}", b.timezone, d.timezone));
                }
                if d.prompt != b.prompt {
                    changes.push(format!(
                        "prompt \"{}\" → \"{}\"",
                        excerpt(&b.prompt),
                        excerpt(&d.prompt)
                    ));
                }
                if (&d.channel_kind, &d.channel_key) != (&b.channel_kind, &b.channel_key) {
                    changes.push(format!(
                        "delivery {} → {}",
                        describe_stored(&b.channel_kind, &b.channel_key, requester),
                        describe_stored(&d.channel_kind, &d.channel_key, requester)
                    ));
                }
            }
            format!("change {target}: {}", changes.join("; "))
        }
        ProposalKind::Delete => format!("delete {target}"),
        ProposalKind::Resume => format!("resume {target}"),
    }
}

/// `schedule_list`.
struct ListTool(Arc<Shared>);

impl ListTool {
    fn definition_static() -> Value {
        json!({
            "name": SCHEDULE_LIST,
            "description": "List your own schedules (scheduled runs of a prompt by cron) and your pending schedule proposals. Shows each schedule's id, cron expression, time zone, status (active or paused), next run time, delivery destination, prompt and most recent run. Read-only.",
            "input_schema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        })
    }
}

#[async_trait]
impl Tool for ListTool {
    fn category(&self) -> ToolCategory {
        ToolCategory::Schedules
    }

    fn name(&self) -> &str {
        SCHEDULE_LIST
    }

    fn definition(&self) -> Value {
        Self::definition_static()
    }

    async fn call(&self, ctx: &ToolContext<'_>, _input: Value) -> Result<ToolOutput, ToolFatal> {
        let service = self.0.service(ctx.agent.tenant_id);
        let requester = &self.0.origin.requester;
        let schedules = match service.list(&ctx.agent.id).await {
            Ok(s) => s,
            Err(e) => return Ok(error_output(ctx.agent, e)),
        };
        let pending = match service.pending_proposals(Some(&ctx.agent.id)).await {
            Ok(p) => p,
            Err(e) => return Ok(error_output(ctx.agent, e)),
        };
        let mut out = String::new();
        if schedules.is_empty() {
            out.push_str("You have no schedules.\n");
        } else {
            let _ = writeln!(
                out,
                "Your schedules ({} of at most {MAX_SCHEDULES_PER_AGENT}, pending create proposals included):",
                schedules.len()
            );
            for s in &schedules {
                format_schedule(&mut out, s, requester);
            }
        }
        if !pending.is_empty() {
            out.push_str("Pending proposals (waiting for an admin):\n");
            for p in &pending {
                let _ = writeln!(
                    out,
                    "- proposal {}: {}; expires {}",
                    p.id,
                    proposal_summary(p, requester),
                    format_utc(&p.expires_at)
                );
            }
        }
        Ok(ToolOutput::ok(truncate(out, ctx.max_result_bytes)))
    }
}

/// Reads a schedule id given as a string or a number.
fn schedule_id(value: Option<&Value>) -> Result<agents_store::ScheduleId, ToolOutput> {
    let raw = match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        None | Some(Value::Null) => return Err(invalid("`schedule_id` is required")),
        Some(_) => return Err(invalid("`schedule_id` must be a string")),
    };
    ScheduleService::parse_id(&raw).map_err(|_| {
        ToolOutput::error(
            "schedule not found: use schedule_list to see this agent's schedules and their ids",
        )
    })
}

/// `schedule_pause`.
struct PauseTool(Arc<Shared>);

impl PauseTool {
    fn definition_static() -> Value {
        json!({
            "name": SCHEDULE_PAUSE,
            "description": "Pause one of your schedules right away (no approval needed). A paused schedule does not run until an admin resumes it; to ask for that, use schedule_propose with kind \"resume\".",
            "input_schema": {
                "type": "object",
                "properties": {
                    "schedule_id": {
                        "type": "string",
                        "description": "Id of the schedule, as shown by schedule_list."
                    }
                },
                "required": ["schedule_id"],
                "additionalProperties": false
            }
        })
    }
}

#[async_trait]
impl Tool for PauseTool {
    fn category(&self) -> ToolCategory {
        ToolCategory::Schedules
    }

    fn name(&self) -> &str {
        SCHEDULE_PAUSE
    }

    fn definition(&self) -> Value {
        Self::definition_static()
    }

    async fn call(&self, ctx: &ToolContext<'_>, input: Value) -> Result<ToolOutput, ToolFatal> {
        let id = match schedule_id(input.get("schedule_id")) {
            Ok(id) => id,
            Err(out) => return Ok(out),
        };
        let service = self.0.service(ctx.agent.tenant_id);
        let out = match service
            .pause_by(&ctx.agent.id, &self.0.actor(ctx), id)
            .await
        {
            Ok(()) => {
                tracing::info!(agent = %ctx.agent.id, run = %ctx.run_id, schedule = %id, "schedule paused by agent");
                ToolOutput::ok(format!(
                    "Schedule {id} is paused. It will not run until an admin resumes it."
                ))
            }
            Err(e) => error_output(ctx.agent, e),
        };
        Ok(out)
    }
}

/// Input of `schedule_propose`. No requester, recipient or agent fields:
/// those come from the run.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProposeInput {
    kind: String,
    #[serde(default)]
    schedule_id: Option<Value>,
    #[serde(default)]
    cron: Option<String>,
    #[serde(default)]
    timezone: Option<String>,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    delivery: Option<String>,
    #[serde(default)]
    channel_id: Option<String>,
}

impl ProposeInput {
    fn has_settings(&self) -> bool {
        self.cron.is_some()
            || self.timezone.is_some()
            || self.prompt.is_some()
            || self.delivery.is_some()
            || self.channel_id.is_some()
    }
}

/// `schedule_propose`.
struct ProposeTool(Arc<Shared>);

impl ProposeTool {
    /// The destination asked for, or `None` if neither `delivery` nor
    /// `channel_id` was given.
    fn delivery(&self, input: &ProposeInput) -> Result<Option<ScheduleDelivery>, ToolOutput> {
        let origin = &self.0.origin;
        let kind = origin.channel_kind.clone();
        match (input.delivery.as_deref(), input.channel_id.as_deref()) {
            (None, None) => Ok(None),
            (Some("direct_message"), None) => Ok(Some(ScheduleDelivery::direct_message(
                kind,
                origin.requester.clone(),
            ))),
            (Some("direct_message"), Some(_)) => Err(invalid(
                "`channel_id` cannot be combined with delivery \"direct_message\"",
            )),
            (Some("channel") | None, channel) => {
                let named = channel.map(str::trim).filter(|c| !c.is_empty());
                if origin.is_direct() {
                    // The direct message is not a channel: one bound to
                    // this agent must be named (the scheduler checks the
                    // binding).
                    return match named {
                        Some(c) if c != origin.channel_id => {
                            Ok(Some(ScheduleDelivery::channel(kind, c)))
                        }
                        _ => Err(direct_channel_required()),
                    };
                }
                let channel = named.unwrap_or(&origin.channel_id);
                Ok(Some(ScheduleDelivery::channel(kind, channel)))
            }
            (Some(other), _) => Err(invalid(format!(
                "unknown delivery {other:?}; use \"channel\" or \"direct_message\""
            ))),
        }
    }

    fn change(&self, input: ProposeInput) -> Result<ScheduleChange, ToolOutput> {
        match input.kind.as_str() {
            "create" => {
                if input.schedule_id.as_ref().is_some_and(|v| !v.is_null()) {
                    return Err(invalid("`schedule_id` is not used when creating"));
                }
                let delivery = self.delivery(&input)?.unwrap_or_else(|| {
                    let origin = &self.0.origin;
                    if origin.is_direct() {
                        // "Here" in a direct message means the requester.
                        ScheduleDelivery::direct_message(
                            origin.channel_kind.clone(),
                            origin.requester.clone(),
                        )
                    } else {
                        ScheduleDelivery::channel(
                            origin.channel_kind.clone(),
                            origin.channel_id.clone(),
                        )
                    }
                });
                reject_line_direct_message(Some(&delivery))?;
                let (Some(cron), Some(prompt)) = (input.cron, input.prompt) else {
                    return Err(invalid("`cron` and `prompt` are required when creating"));
                };
                Ok(ScheduleChange::Create(ScheduleDraftInput {
                    cron,
                    timezone: input
                        .timezone
                        .unwrap_or_else(|| DEFAULT_TIMEZONE.to_owned()),
                    prompt,
                    delivery,
                }))
            }
            "update" => {
                let id = schedule_id(input.schedule_id.as_ref())?;
                if !input.has_settings() {
                    return Err(invalid(
                        "give at least one of `cron`, `timezone`, `prompt`, `delivery`, `channel_id` to change",
                    ));
                }
                let delivery = self.delivery(&input)?;
                reject_line_direct_message(delivery.as_ref())?;
                Ok(ScheduleChange::Update {
                    id,
                    changes: ScheduleChanges {
                        cron: input.cron,
                        timezone: input.timezone,
                        prompt: input.prompt,
                        delivery,
                    },
                })
            }
            kind @ ("delete" | "resume") => {
                let id = schedule_id(input.schedule_id.as_ref())?;
                if input.has_settings() {
                    return Err(invalid(format!(
                        "only `schedule_id` is used for kind \"{kind}\""
                    )));
                }
                Ok(if kind == "delete" {
                    ScheduleChange::Delete { id }
                } else {
                    ScheduleChange::Resume { id }
                })
            }
            other => Err(invalid(format!(
                "unknown kind {other:?}; use \"create\", \"update\", \"delete\" or \"resume\""
            ))),
        }
    }
}

impl ProposeTool {
    fn definition_static() -> Value {
        json!({
            "name": SCHEDULE_PROPOSE,
            "description": format!(
                "Propose a change to your schedules: create a new schedule, update one, delete one or resume a paused one. \
        A proposal changes nothing by itself: a workspace admin must approve it (buttons in this thread, or the console) within 24 hours. \
        The proposal is recorded as requested by the user who sent the current message. Results go to a channel bound to you (by default the current one) or, with delivery \"direct_message\", to that user only. \
        In a direct-message conversation the default is a direct message to that user, and delivery \"channel\" needs `channel_id`. \
        Limits: at most {MAX_SCHEDULES_PER_AGENT} schedules per agent, pending create proposals included; runs must be at least the platform's minimum interval apart. \
        You cannot run a schedule immediately."
            ),
            "input_schema": {
                "type": "object",
                "properties": {
                    "kind": {
                        "type": "string",
                        "enum": ["create", "update", "delete", "resume"],
                        "description": "What to propose."
                    },
                    "schedule_id": {
                        "type": "string",
                        "description": "The schedule to update, delete or resume (from schedule_list). Not used for create."
                    },
                    "cron": {
                        "type": "string",
                        "description": "Five-field cron expression: minute hour day-of-month month day-of-week, e.g. \"0 9 * * 1-5\". Required for create."
                    },
                    "timezone": {
                        "type": "string",
                        "description": "IANA time zone the cron expression is evaluated in, e.g. \"Asia/Taipei\". For create it defaults to the workspace time zone (UTC if the workspace has none set); ask the user if unsure."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "The instructions you will be given on each scheduled run (a new conversation without this chat's context, and without schedule tools). Required for create."
                    },
                    "delivery": {
                        "type": "string",
                        "enum": ["channel", "direct_message"],
                        "description": "Where results go: \"channel\" (a new thread per run in channel_id, default the current channel) or \"direct_message\" (a direct message to the user who sent the current message)."
                    },
                    "channel_id": {
                        "type": "string",
                        "description": "For delivery \"channel\": a channel bound to you. Defaults to the current channel; required in a direct-message conversation."
                    }
                },
                "required": ["kind"],
                "additionalProperties": false
            }
        })
    }
}

#[async_trait]
impl Tool for ProposeTool {
    fn category(&self) -> ToolCategory {
        ToolCategory::Schedules
    }

    fn name(&self) -> &str {
        SCHEDULE_PROPOSE
    }

    fn definition(&self) -> Value {
        Self::definition_static()
    }

    async fn call(&self, ctx: &ToolContext<'_>, input: Value) -> Result<ToolOutput, ToolFatal> {
        let mut input: ProposeInput = match serde_json::from_value(input) {
            Ok(i) => i,
            Err(e) => return Ok(invalid(e)),
        };
        let service = self.0.service(ctx.agent.tenant_id);
        // workspace-timezone D5: a new schedule given no zone gets the
        // workspace's (UTC when it has none); updates keep their zone.
        if input.kind == "create" && input.timezone.is_none() {
            input.timezone = Some(service.default_timezone().await);
        }
        let change = match self.change(input) {
            Ok(c) => c,
            Err(out) => return Ok(out),
        };
        let proposal = match service
            .propose(
                &ctx.agent.id,
                &self.0.actor(ctx),
                change,
                self.0.origin.proposal_origin(),
            )
            .await
        {
            Ok(p) => p,
            Err(e) => return Ok(error_output(ctx.agent, e)),
        };
        tracing::info!(agent = %ctx.agent.id, run = %ctx.run_id, proposal = %proposal.id, kind = proposal.kind.as_str(), "schedule proposal created");
        self.0
            .tooling
            .cards
            .proposal_created(ctx.agent, &proposal)
            .await;
        let text = format!(
            "Proposal {id} created: {summary}.\nIt needs approval by a workspace admin (the buttons in this thread, or the console) within {hours} hours; nothing changes until then. Tell the user it is waiting for approval.",
            id = proposal.id,
            summary = proposal_summary(&proposal, &self.0.origin.requester),
            hours = PROPOSAL_LIFETIME.num_hours(),
        );
        Ok(ToolOutput::ok(truncate(text, ctx.max_result_bytes)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_direct_message_delivery_is_refused() {
        let line_dm = ScheduleDelivery::direct_message("line", "owner");
        let err = reject_line_direct_message(Some(&line_dm)).unwrap_err();
        assert!(
            format!("{err:?}").contains("LINE direct messages"),
            "{err:?}"
        );
        for ok in [
            ScheduleDelivery::channel("line", "Cgroup"),
            ScheduleDelivery::direct_message("discord", "42"),
            ScheduleDelivery::channel("discord", "123"),
        ] {
            assert!(reject_line_direct_message(Some(&ok)).is_ok());
        }
        assert!(reject_line_direct_message(None).is_ok());
        let console_dm = ScheduleDelivery::direct_message(agents_channel_console::KIND, "p_1");
        assert!(reject_line_direct_message(Some(&console_dm)).is_err());
        let session = ScheduleDelivery::channel(agents_channel_console::KIND, "s_1");
        assert!(reject_line_direct_message(Some(&session)).is_ok());
    }

    #[test]
    fn truncation_keeps_char_boundaries() {
        let t = truncate("é".repeat(100), 80);
        assert!(t.len() <= 80 && t.contains("[truncated"));
        assert_eq!(truncate("short".into(), 80), "short");
    }

    #[test]
    fn tool_definitions_are_named_and_take_no_requester() {
        let tooling_free_defs = [
            ListTool::definition_static(),
            PauseTool::definition_static(),
            ProposeTool::definition_static(),
        ];
        for (def, name) in tooling_free_defs.iter().zip(SCHEDULE_TOOL_NAMES) {
            assert_eq!(def["name"], name);
            let props = def["input_schema"]["properties"].as_object().unwrap();
            for forbidden in ["requester", "user_id", "recipient", "agent", "origin"] {
                assert!(!props.contains_key(forbidden), "{name}: {forbidden}");
            }
            assert_eq!(def["input_schema"]["additionalProperties"], false);
        }
    }

    #[test]
    fn propose_input_rejects_unknown_fields() {
        let err = serde_json::from_value::<ProposeInput>(
            json!({"kind": "create", "requester": "someone-else"}),
        )
        .unwrap_err();
        assert!(err.to_string().contains("requester"), "{err}");
    }
}
