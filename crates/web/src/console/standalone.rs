//! A [`Scheduler`] for consoles running without the platform daemon: tests
//! and the preview example (`examples/console_preview.rs`). The daemon
//! passes its own scheduler in [`super::ConsoleDeps::scheduler`].
//!
//! The scheduler sees the agents of an [`AgentDirectory`], uses the
//! console's [`Clock`], accepts Discord destinations and never executes
//! anything: runs started with "Run now" finish at once with a fixed reply
//! that cannot be delivered (no bot is attached).

use std::sync::Arc;

use agents_core::channel::{ChannelAdapter, ConversationRef, TenantChannels};
use agents_core::{AgentId, AgentSpec, TenantId};
use agents_scheduler::{
    AllowAll, ScheduleAgents, ScheduledRun, ScheduledRunner, Scheduler, SchedulerDeps,
    SchedulerSettings,
};
use agents_store::{Schedule, Store};
use agents_tenancy::AgentDirectory;
use async_trait::async_trait;
use chrono::{DateTime, Utc};

use super::Clock;

/// The scheduler's view of the console's agent directory.
struct DirectoryAgents(Arc<AgentDirectory>);

impl ScheduleAgents for DirectoryAgents {
    fn all(&self) -> Vec<AgentSpec> {
        self.0.all()
    }

    fn by_slug(&self, tenant: TenantId, slug: &AgentId) -> Option<AgentSpec> {
        self.0.by_slug(tenant, slug)
    }
}

/// The console clock as the scheduler's clock.
struct ConsoleClock(Arc<dyn Clock>);

impl agents_scheduler::Clock for ConsoleClock {
    fn now(&self) -> DateTime<Utc> {
        self.0.now()
    }
}

/// Supports Discord destinations without a connected bot.
struct NoBots;

impl TenantChannels for NoBots {
    fn channel(&self, _tenant: TenantId, _kind: &str) -> Option<Arc<dyn ChannelAdapter>> {
        None
    }

    fn supports(&self, kind: &str) -> bool {
        kind == agents_channel_discord::KIND
    }
}

/// Answers every run with a fixed text without calling a model.
struct NoRuns;

#[async_trait]
impl ScheduledRunner for NoRuns {
    async fn run(&self, _agent: &AgentSpec, _schedule: &Schedule) -> ScheduledRun {
        ScheduledRun {
            succeeded: true,
            text: "(not executed: console without a runtime)".to_owned(),
            detail: String::new(),
            conversation: None,
        }
    }

    async fn delivered(
        &self,
        _agent: &AgentSpec,
        _run: &ScheduledRun,
        _conversation: &ConversationRef,
    ) {
    }
}

/// A scheduler over `directory`'s agents that executes nothing (see the
/// module docs). Its loop is not started; nothing fires on its own.
pub fn scheduler(
    store: Store,
    directory: Arc<AgentDirectory>,
    clock: Arc<dyn Clock>,
    settings: SchedulerSettings,
) -> Scheduler {
    Scheduler::new(SchedulerDeps {
        store,
        runner: Arc::new(NoRuns),
        channels: Arc::new(NoBots),
        agents: Arc::new(DirectoryAgents(directory)),
        clock: Arc::new(ConsoleClock(clock)),
        settings,
        gate: Arc::new(AllowAll),
    })
}
