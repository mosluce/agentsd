//! Cron-based scheduled runs of agent prompts.
//!
//! * [`ScheduleService`] is the business logic behind `/schedule`, the
//!   console and the agents' schedule tools: create, change, list, pause,
//!   resume, delete and trigger schedules, bound to one tenant
//!   ([`Scheduler::service`]) and always scoped to one of its agents. Every
//!   change names its [`Actor`]; agents may only list, pause and
//!   [propose](ScheduleService::propose) changes, which an admin approves
//!   or rejects ([`ScheduleService::approve`], [`ScheduleService::reject`]).
//!   Proposals expire after [`PROPOSAL_LIFETIME`] (swept by the tick); every
//!   decision is broadcast as a [`ProposalEvent`]
//!   ([`Scheduler::proposal_events`]).
//! * Results go to a new thread in a channel bound to the agent, or as a
//!   direct message to the person the schedule is for
//!   ([`ScheduleDelivery`]). A failed delivery is recorded on the run and
//!   never redirected elsewhere.
//! * Each agent has at most [`MAX_SCHEDULES_PER_AGENT`] schedules, pending
//!   `create` proposals included.
//! * [`Scheduler`] executes due schedules: on startup it closes runs left
//!   unfinished by a crash and catches up missed runs (see
//!   [`Scheduler::startup`]); afterwards it polls every
//!   [`SchedulerSettings::tick_interval`] (see [`Scheduler::tick`]).
//!
//! The agents come from [`ScheduleAgents`] (the platform's shared agent
//! directory, across all tenants), so changes made in the console apply on
//! the next tick. Every scheduled run is executed by a [`ScheduledRunner`]
//! in a new conversation and delivers its result (or the failure reason) to
//! a new conversation in the schedule's channel, through the channel
//! adapter of the schedule's tenant ([`TenantChannels`]); follow-up
//! messages there continue the run's conversation. All time comes from an
//! injectable [`Clock`].
//!
//! [`TenantChannels`]: agents_core::channel::TenantChannels
//!
//! # Gate
//!
//! Before a run starts, an injected [`RunGate`] is consulted with the
//! schedule's tenant and agent. [`SkipReason::Quota`] consumes the fire time
//! and records a `skipped` run; the other reasons (suspended tenant, missing
//! or disabled agent) leave the schedule untouched, so after a resume the
//! usual catch-up policy applies: at most one run, and only if the most
//! recent missed fire time is within the catch-up window (checked both by
//! [`Scheduler::startup`] and by [`Scheduler::tick`]).
//!
//! A [`DeliveryCheck`] set with [`Scheduler::set_delivery_check`] is
//! consulted right before a run executes: when the destination can no
//! longer receive results (a released LINE group), the prompt is not run
//! and a delivery failure is recorded instead; the schedule stays enabled.
//!
//! # Disabled agents
//!
//! Schedules of disabled agents are neither executed nor touched: their
//! `next_run_at` does not advance while the agent is disabled, and no run or
//! skip records are written. When an agent is re-enabled (in the console),
//! the next tick applies the usual catch-up policy to the stale
//! `next_run_at` (at most one run, only within the catch-up window) and then
//! resumes the normal cadence.

mod agents;
mod clock;
mod cron;
mod delivery;
mod error;
mod gate;
mod proposals;
mod runner;
mod scheduler;
mod service;

use std::time::Duration;

use agents_core::config::LimitsConfig;

pub use agents::{ScheduleAgents, StaticAgents};
pub use clock::{Clock, ManualClock, SystemClock};
pub use cron::CronSchedule;
pub use delivery::{DIRECT_MESSAGE_SUFFIX, ScheduleDelivery};
pub use error::ScheduleError;
pub use gate::{AllowAll, DeliveryCheck, GateDecision, RunGate, SkipReason};
pub use proposals::{
    DecisionSource, PROPOSAL_LIFETIME, ProposalEvent, ProposalOutcome, ScheduleChange, failure_text,
};
pub use runner::{ScheduledRun, ScheduledRunner};
pub use scheduler::{Scheduler, SchedulerDeps, StartupReport, TickReport};
pub use service::{
    Actor, CreatedSchedule, NewScheduleRequest, ScheduleChanges, ScheduleDraftInput, ScheduleInfo,
    ScheduleService, ScheduleStatus,
};

/// Maximum number of schedules per agent; pending `create` proposals count
/// too (agent-schedules design D3).
pub const MAX_SCHEDULES_PER_AGENT: u32 = 10;

/// Default polling period of the scheduler loop.
pub const DEFAULT_TICK_INTERVAL: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchedulerSettings {
    /// How often the scheduler looks for due schedules.
    pub tick_interval: Duration,
    /// Minimum gap between two consecutive fire times of a new schedule.
    pub min_interval: Duration,
    /// After a restart, a missed run is caught up only if its fire time is at
    /// most this long ago.
    pub catch_up_window: Duration,
    /// Timeout of one scheduled run.
    pub run_timeout: Duration,
}

impl SchedulerSettings {
    pub fn from_limits(limits: &LimitsConfig) -> Self {
        Self {
            tick_interval: DEFAULT_TICK_INTERVAL,
            min_interval: Duration::from_secs(limits.schedule_min_interval_secs),
            catch_up_window: Duration::from_secs(limits.schedule_catch_up_secs),
            run_timeout: Duration::from_secs(limits.run_timeout_secs),
        }
    }
}

impl Default for SchedulerSettings {
    fn default() -> Self {
        Self::from_limits(&LimitsConfig::default())
    }
}
