//! line-shared-oa 7.1: the delivery check runs before a scheduled run
//! executes (a refused destination is not run, the failure is recorded and
//! the schedule stays enabled), and results are sent with the `Schedule`
//! purpose and the schedule's agent.

mod common;

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration as StdDuration;

use agents_core::channel::{
    ChannelAdapter, ChannelError, ConversationRef, InboundHandler, OutboundContext,
    OutboundMessage, OutboundPurpose, OutboundTarget, SharedChannels,
};
use agents_core::testing::agent_spec;
use agents_core::{AgentSpec, TenantId};
use agents_scheduler::{
    AllowAll, DeliveryCheck, ManualClock, NewScheduleRequest, ScheduleDelivery, Scheduler,
    SchedulerDeps, SchedulerSettings,
};
use agents_store::{DeliveryStatus, RunStatus, ScheduleId, Store};
use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use common::FakeRunner;

const KIND: &str = "ctx";

/// Records every send with its context.
#[derive(Default)]
struct ContextChannel {
    sent: Mutex<Vec<(OutboundTarget, OutboundContext)>>,
}

#[async_trait]
impl ChannelAdapter for ContextChannel {
    fn kind(&self) -> &'static str {
        KIND
    }

    async fn run(&self, _handler: Arc<dyn InboundHandler>) -> Result<(), ChannelError> {
        Ok(())
    }

    async fn send(
        &self,
        target: OutboundTarget,
        msg: OutboundMessage,
    ) -> Result<ConversationRef, ChannelError> {
        self.send_with(target, msg, OutboundContext::default())
            .await
    }

    async fn send_with(
        &self,
        target: OutboundTarget,
        _msg: OutboundMessage,
        context: OutboundContext,
    ) -> Result<ConversationRef, ChannelError> {
        let key = match &target {
            OutboundTarget::NewConversation { channel_key, .. } => channel_key.clone(),
            _ => "?".to_owned(),
        };
        self.sent.lock().unwrap().push((target, context));
        Ok(ConversationRef {
            channel_kind: KIND.into(),
            channel_key: key,
            conversation_key: "sched:1".into(),
        })
    }

    async fn indicate_working(&self, _c: &ConversationRef) -> Result<(), ChannelError> {
        Ok(())
    }
}

/// Refuses the channels listed in `gone`.
#[derive(Default)]
struct GoneChannels {
    gone: Mutex<HashSet<String>>,
    checked: Mutex<Vec<(TenantId, ScheduleDelivery)>>,
}

#[async_trait]
impl DeliveryCheck for GoneChannels {
    async fn check(&self, tenant: TenantId, destination: &ScheduleDelivery) -> Result<(), String> {
        self.checked
            .lock()
            .unwrap()
            .push((tenant, destination.clone()));
        if self.gone.lock().unwrap().contains(destination.stored_key()) {
            return Err("the group is not claimed by this workspace".into());
        }
        Ok(())
    }
}

struct H {
    store: Store,
    runner: Arc<FakeRunner>,
    channel: Arc<ContextChannel>,
    scheduler: Scheduler,
    agent: AgentSpec,
}

async fn harness() -> H {
    let mut agent = agent_spec("agent-a");
    agent.tenant_id = TenantId::random();
    agent.key = agents_core::AgentKey::derive(agent.tenant_id, &agent.id);
    let store = Store::open_in_memory().await.unwrap();
    agents_store::testing::register_test_agents(&store, std::slice::from_ref(&agent))
        .await
        .unwrap();
    store
        .tenant(agent.tenant_id)
        .bind_channel(KIND, "G1", agent.key, "admin")
        .await
        .unwrap();
    let runner = Arc::new(FakeRunner::default());
    let channel = Arc::new(ContextChannel::default());
    let scheduler = Scheduler::new(SchedulerDeps {
        store: store.clone(),
        runner: runner.clone(),
        channels: Arc::new(SharedChannels::new(vec![channel.clone()])),
        agents: Arc::new(agents_scheduler::StaticAgents::new(vec![agent.clone()])),
        clock: Arc::new(ManualClock::new(
            Utc.with_ymd_and_hms(2026, 1, 1, 10, 30, 0).unwrap(),
        )),
        gate: Arc::new(AllowAll),
        settings: SchedulerSettings {
            tick_interval: StdDuration::from_secs(15),
            min_interval: StdDuration::from_secs(300),
            catch_up_window: StdDuration::from_secs(3600),
            run_timeout: StdDuration::from_secs(5),
        },
    });
    H {
        store,
        runner,
        channel,
        scheduler,
        agent,
    }
}

impl H {
    async fn add(&self) -> ScheduleId {
        self.scheduler
            .service(self.agent.tenant_id)
            .add(
                &self.agent.id,
                NewScheduleRequest {
                    channel_kind: KIND.into(),
                    channel_key: "G1".into(),
                    cron: "0 9 * * *".into(),
                    timezone: "UTC".into(),
                    prompt: "daily report".into(),
                    created_by: "admin".into(),
                },
            )
            .await
            .unwrap()
            .id
    }

    async fn run_now(&self, id: ScheduleId) {
        self.scheduler
            .service(self.agent.tenant_id)
            .run_now(&self.agent.id, id)
            .await
            .unwrap();
        self.scheduler.wait_idle().await;
    }

    async fn runs(&self, id: ScheduleId) -> Vec<agents_store::ScheduleRun> {
        self.store
            .tenant(self.agent.tenant_id)
            .list_runs(self.agent.key, id, 10)
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn results_are_sent_with_the_schedule_purpose_and_agent() {
    let h = harness().await;
    let id = h.add().await;
    h.run_now(id).await;
    let sent = h.channel.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert!(matches!(
        &sent[0].0,
        OutboundTarget::NewConversation { channel_key, .. } if channel_key == "G1"
    ));
    assert_eq!(
        sent[0].1,
        OutboundContext {
            purpose: OutboundPurpose::Schedule,
            agent: Some(h.agent.key),
        }
    );
}

#[tokio::test]
async fn refused_destination_is_not_run_and_recorded_as_a_delivery_failure() {
    let h = harness().await;
    let check = Arc::new(GoneChannels::default());
    h.scheduler.set_delivery_check(check.clone());
    let id = h.add().await;

    // Passes the check: runs and delivers.
    h.run_now(id).await;
    assert_eq!(h.runner.executed_agents().len(), 1);
    assert_eq!(
        check.checked.lock().unwrap().clone(),
        vec![(h.agent.tenant_id, ScheduleDelivery::channel(KIND, "G1"))]
    );

    // The group is gone: nothing is executed or sent.
    check.gone.lock().unwrap().insert("G1".into());
    h.run_now(id).await;
    assert_eq!(h.runner.executed_agents().len(), 1, "prompt not executed");
    assert_eq!(h.channel.sent.lock().unwrap().len(), 1, "nothing sent");
    let runs = h.runs(id).await;
    assert_eq!(runs.len(), 2);
    let last = runs
        .iter()
        .find(|r| r.status == RunStatus::Failed)
        .expect("a failed run is recorded");
    assert!(last.detail.contains("delivery failed"), "{}", last.detail);
    assert_eq!(
        last.delivery,
        Some(DeliveryStatus::Failed {
            error: "the group is not claimed by this workspace".into()
        })
    );
    // The schedule stays enabled.
    let s = h
        .store
        .tenant(h.agent.tenant_id)
        .schedule(h.agent.key, id)
        .await
        .unwrap()
        .unwrap();
    assert!(!s.paused);

    // A second check is ignored (the first stays).
    h.scheduler
        .set_delivery_check(Arc::new(GoneChannels::default()));
    h.run_now(id).await;
    assert_eq!(h.runner.executed_agents().len(), 1);
}
