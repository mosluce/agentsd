//! Implementation of the Discord adapter's `/schedule` backend on top of the
//! scheduler, one instance per tenant (the tenant-scoped bindings, agents and
//! access checks live in `agents_channel_discord::store_backends`). Google
//! connectors have no Discord commands; the console sets them up
//! (connectors-to-console).

use std::fmt::Write as _;

use agents_channel_discord::{CommandContext, CommandResult, ScheduleCommands};
use agents_core::AgentId;
use agents_scheduler::{
    Actor, NewScheduleRequest, ScheduleError, ScheduleInfo, ScheduleService, ScheduleStatus,
};
use async_trait::async_trait;
use chrono::{DateTime, TimeZone};

/// Shown when a backend fails for a reason the user cannot act on.
const INTERNAL_ERROR: &str = "Something went wrong; please try again later.";
/// Ephemeral replies must fit in one Discord message.
const MAX_REPLY_CHARS: usize = 1900;
const PROMPT_EXCERPT_CHARS: usize = 60;

/// `/schedule …` of one tenant over the scheduler's [`ScheduleService`]
/// bound to that tenant.
pub struct ScheduleBackend {
    service: ScheduleService,
    channel_kind: String,
}

impl ScheduleBackend {
    pub fn new(channel_kind: impl Into<String>, service: ScheduleService) -> Self {
        Self {
            service,
            channel_kind: channel_kind.into(),
        }
    }

    fn service(&self) -> Result<&ScheduleService, String> {
        Ok(&self.service)
    }
}

/// The admin running a `/schedule` command (the command layer checked the
/// admin role).
fn member(ctx: &CommandContext) -> Actor {
    Actor::Member(ctx.user_id.clone())
}

/// User-facing text of a schedule error; internal errors are logged instead.
fn schedule_error(e: ScheduleError) -> String {
    match e {
        ScheduleError::Store(e) => {
            tracing::error!(error = %e, "schedule command failed");
            INTERNAL_ERROR.to_owned()
        }
        ScheduleError::NotFound => {
            "Schedule not found. Use `/schedule list` to see this agent's schedules.".to_owned()
        }
        other => capitalize(&other.to_string()),
    }
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// `2026-11-02 09:00 (Asia/Taipei)`.
fn format_time<Tz: TimeZone>(t: &DateTime<Tz>, zone: &str) -> String
where
    Tz::Offset: std::fmt::Display,
{
    format!("{} ({zone})", t.format("%Y-%m-%d %H:%M"))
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

fn channel_mention(kind: &str, key: &str) -> String {
    match agents_scheduler::ScheduleDelivery::from_stored(kind, key) {
        agents_scheduler::ScheduleDelivery::Channel { channel_kind, .. }
            if channel_kind == agents_channel_discord::KIND =>
        {
            format!("<#{key}>")
        }
        agents_scheduler::ScheduleDelivery::DirectMessage { channel_kind, .. }
            if channel_kind == agents_channel_discord::KIND =>
        {
            format!("direct message to <@{key}>")
        }
        // Named on the console's Chat page; Discord only shows its id.
        agents_scheduler::ScheduleDelivery::Channel { channel_kind, .. }
            if channel_kind == agents_channel_console::KIND =>
        {
            format!("console session {key}")
        }
        _ => format!("{kind}:{key}"),
    }
}

/// Formats `/schedule list` output, truncated to fit one message.
pub fn format_schedule_list(agent: &AgentId, schedules: &[ScheduleInfo]) -> String {
    if schedules.is_empty() {
        return format!("Agent `{agent}` has no schedules. Add one with `/schedule add`.");
    }
    let mut out = format!("Schedules of `{agent}`:");
    for (i, s) in schedules.iter().enumerate() {
        let status = match s.status {
            ScheduleStatus::Active => "active",
            ScheduleStatus::Paused => "paused",
        };
        let next = match s.status {
            ScheduleStatus::Active => format!("next {}", format_time(&s.next_run_at, &s.timezone)),
            ScheduleStatus::Paused => "not running".to_owned(),
        };
        let line = format!(
            "\n- `{}` · `{}` ({}) · {status} · {next} · {} · {}",
            s.id,
            s.cron,
            s.timezone,
            channel_mention(&s.channel_kind, &s.channel_key),
            excerpt(&s.prompt)
        );
        if out.chars().count() + line.chars().count() > MAX_REPLY_CHARS {
            let _ = write!(out, "\n… and {} more", schedules.len() - i);
            break;
        }
        out.push_str(&line);
    }
    out
}

#[async_trait]
impl ScheduleCommands for ScheduleBackend {
    async fn add(
        &self,
        ctx: &CommandContext,
        cron: &str,
        timezone: Option<&str>,
        prompt: &str,
    ) -> CommandResult {
        let service = self.service()?;
        // workspace-timezone D5: none given → the workspace's zone (or UTC).
        let timezone = match timezone.map(str::trim).filter(|t| !t.is_empty()) {
            Some(tz) => tz.to_owned(),
            None => service.default_timezone().await,
        };
        let request = NewScheduleRequest {
            channel_kind: self.channel_kind.clone(),
            channel_key: ctx.channel_id.clone(),
            cron: cron.to_owned(),
            timezone,
            prompt: prompt.to_owned(),
            created_by: ctx.user_id.clone(),
        };
        let created = service
            .add(&ctx.agent, request)
            .await
            .map_err(schedule_error)?;
        Ok(format!(
            "Created schedule `{}` for `{}`. Next run: {}. Results will be posted in {}.",
            created.id,
            ctx.agent,
            format_time(&created.next_run_at, created.next_run_at.timezone().name()),
            channel_mention(&self.channel_kind, &ctx.channel_id)
        ))
    }

    async fn list(&self, ctx: &CommandContext) -> CommandResult {
        let schedules = self
            .service()?
            .list(&ctx.agent)
            .await
            .map_err(schedule_error)?;
        Ok(format_schedule_list(&ctx.agent, &schedules))
    }

    async fn pause(&self, ctx: &CommandContext, schedule_id: &str) -> CommandResult {
        let service = self.service()?;
        let id = ScheduleService::parse_id(schedule_id).map_err(schedule_error)?;
        service
            .pause_by(&ctx.agent, &member(ctx), id)
            .await
            .map_err(schedule_error)?;
        Ok(format!("Paused schedule `{id}`."))
    }

    async fn resume(&self, ctx: &CommandContext, schedule_id: &str) -> CommandResult {
        let service = self.service()?;
        let id = ScheduleService::parse_id(schedule_id).map_err(schedule_error)?;
        let next = service
            .resume_by(&ctx.agent, &member(ctx), id)
            .await
            .map_err(schedule_error)?;
        Ok(format!(
            "Resumed schedule `{id}`. Next run: {}.",
            format_time(&next, next.timezone().name())
        ))
    }

    async fn delete(&self, ctx: &CommandContext, schedule_id: &str) -> CommandResult {
        let service = self.service()?;
        let id = ScheduleService::parse_id(schedule_id).map_err(schedule_error)?;
        service
            .delete_by(&ctx.agent, &member(ctx), id)
            .await
            .map_err(schedule_error)?;
        Ok(format!("Deleted schedule `{id}`."))
    }

    async fn run(&self, ctx: &CommandContext, schedule_id: &str) -> CommandResult {
        let service = self.service()?;
        let id = ScheduleService::parse_id(schedule_id).map_err(schedule_error)?;
        service
            .run_now_by(&ctx.agent, &member(ctx), id)
            .await
            .map_err(schedule_error)?;
        Ok(format!(
            "Started schedule `{id}` now; the result will be posted in a new thread. The next scheduled run is unchanged."
        ))
    }
}
