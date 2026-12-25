//! Fake [`ScheduledRunner`] shared by the scheduler tests.

#![allow(dead_code)]

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use agents_core::channel::ConversationRef;
use agents_core::{AgentId, AgentSpec};
use agents_scheduler::{ScheduledRun, ScheduledRunner};
use agents_store::{ConversationId, Schedule};
use async_trait::async_trait;
use uuid::Uuid;

/// One executed run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Executed {
    pub agent: AgentId,
    pub prompt: String,
    pub conversation: ConversationId,
}

/// Replies with the schedule's prompt in a new conversation, unless a
/// failure is queued.
#[derive(Default)]
pub struct FakeRunner {
    pub executed: Mutex<Vec<Executed>>,
    /// Queued failures `(user text, detail)`, used in order.
    pub failures: Mutex<VecDeque<(String, String)>>,
    /// `(agent, run conversation, delivered conversation)`.
    pub delivered: Mutex<Vec<(AgentId, Option<ConversationId>, ConversationRef)>>,
    /// Artificial execution delay.
    pub delay: Option<Duration>,
}

impl FakeRunner {
    pub fn with_delay(delay: Duration) -> Self {
        Self {
            delay: Some(delay),
            ..Self::default()
        }
    }

    pub fn push_failure(&self, text: &str, detail: &str) {
        self.failures
            .lock()
            .unwrap()
            .push_back((text.to_owned(), detail.to_owned()));
    }

    pub fn executed_agents(&self) -> Vec<AgentId> {
        self.executed
            .lock()
            .unwrap()
            .iter()
            .map(|e| e.agent.clone())
            .collect()
    }

    pub fn conversations(&self) -> Vec<ConversationId> {
        self.executed
            .lock()
            .unwrap()
            .iter()
            .map(|e| e.conversation)
            .collect()
    }
}

#[async_trait]
impl ScheduledRunner for FakeRunner {
    async fn run(&self, agent: &AgentSpec, schedule: &Schedule) -> ScheduledRun {
        if let Some(d) = self.delay {
            tokio::time::sleep(d).await;
        }
        let conversation = ConversationId(Uuid::new_v4());
        self.executed.lock().unwrap().push(Executed {
            agent: agent.id.clone(),
            prompt: schedule.prompt.clone(),
            conversation,
        });
        match self.failures.lock().unwrap().pop_front() {
            Some((text, detail)) => ScheduledRun {
                succeeded: false,
                text,
                detail,
                conversation: Some(conversation),
            },
            None => ScheduledRun {
                succeeded: true,
                text: schedule.prompt.clone(),
                detail: String::new(),
                conversation: Some(conversation),
            },
        }
    }

    async fn delivered(
        &self,
        agent: &AgentSpec,
        run: &ScheduledRun,
        conversation: &ConversationRef,
    ) {
        self.delivered.lock().unwrap().push((
            agent.id.clone(),
            run.conversation,
            conversation.clone(),
        ));
    }
}
