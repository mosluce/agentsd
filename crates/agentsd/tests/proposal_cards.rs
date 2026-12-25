//! Schedule proposal cards in Discord (agent-schedules tasks 3.1, 3.2,
//! 3.4) over the real store, scheduler and agent directory, with a fake
//! Discord client: the card is posted in the proposal's thread, only
//! admins of the tenant whose bot received the press can decide, and
//! decisions made in the console or by expiry update the card and are
//! announced in the thread.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration as StdDuration;

use agents_channel_discord::{
    AccessLists, AccessPolicy, ButtonAction, ButtonPress, ButtonResponse, ChannelPlacement,
    DiscordApi, ProposalButtons, ProposalCard, proposals,
};
use agents_core::channel::{ChannelError, ConversationRef, SharedChannels};
use agents_core::testing::{FakeChannel, TEST_TENANT_ID, agent_spec};
use agents_core::{AgentId, AgentKey, AgentSpec, TenantId};
use agents_scheduler::{
    Actor, DecisionSource, ManualClock, ProposalEvent, ScheduleChange, ScheduleDelivery,
    ScheduleDraftInput, ScheduleService, ScheduledRun, ScheduledRunner, Scheduler, SchedulerDeps,
    SchedulerSettings,
};
use agents_store::{ProposalOrigin, ProposalStatus, Schedule, ScheduleProposal, Store};
use agents_tenancy::{AgentDirectory, DirectoryConfig};
use agentsd::proposals::{ProposalCards, TenantApis, TenantProposals};
use async_trait::async_trait;
use chrono::{DateTime, Duration, TimeZone, Utc};
use tokio::sync::broadcast;

const GUILD: &str = "5000";
const ADMIN: &str = "1001";
const ALICE: &str = "2002";
const THREAD: &str = "thread-9";

struct NoRunner;

#[async_trait]
impl ScheduledRunner for NoRunner {
    async fn run(&self, _: &AgentSpec, _: &Schedule) -> ScheduledRun {
        ScheduledRun {
            succeeded: true,
            text: String::new(),
            detail: String::new(),
            conversation: None,
        }
    }
    async fn delivered(&self, _: &AgentSpec, _: &ScheduledRun, _: &ConversationRef) {}
}

/// Records card and message calls; cards get ids `card-1`, `card-2`, …
#[derive(Default)]
struct FakeDiscord {
    calls: Mutex<Vec<String>>,
    cards: Mutex<Vec<ProposalCard>>,
}

impl FakeDiscord {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
    fn last_card(&self) -> ProposalCard {
        self.cards.lock().unwrap().last().cloned().expect("a card")
    }
    fn push(&self, s: String) {
        self.calls.lock().unwrap().push(s);
    }
}

#[async_trait]
impl DiscordApi for FakeDiscord {
    async fn placement(&self, _: &str) -> Result<ChannelPlacement, ChannelError> {
        Ok(ChannelPlacement::Main)
    }
    async fn create_thread_from_message(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<String, ChannelError> {
        unreachable!("no threads are created for proposals")
    }
    async fn create_thread(&self, _: &str, _: &str) -> Result<String, ChannelError> {
        unreachable!("no threads are created for proposals")
    }
    async fn send_message(&self, c: &str, text: &str) -> Result<(), ChannelError> {
        self.push(format!("send {c} {text}"));
        Ok(())
    }
    async fn reply(&self, c: &str, m: &str, text: &str) -> Result<(), ChannelError> {
        self.push(format!("reply {c} {m} {text}"));
        Ok(())
    }
    async fn broadcast_typing(&self, _: &str) -> Result<(), ChannelError> {
        Ok(())
    }
    async fn send_card(&self, c: &str, card: &ProposalCard) -> Result<String, ChannelError> {
        let mut cards = self.cards.lock().unwrap();
        cards.push(card.clone());
        let id = format!("card-{}", cards.len());
        self.push(format!("card {c} {id}"));
        Ok(id)
    }
    async fn edit_card(&self, c: &str, m: &str, card: &ProposalCard) -> Result<(), ChannelError> {
        self.cards.lock().unwrap().push(card.clone());
        self.push(format!("edit {c} {m}"));
        Ok(())
    }
}

/// Each tenant's bot.
#[derive(Default)]
struct Apis(HashMap<TenantId, Arc<FakeDiscord>>);

impl TenantApis for Apis {
    fn api(&self, tenant: TenantId) -> Option<Arc<dyn DiscordApi>> {
        self.0
            .get(&tenant)
            .map(|a| a.clone() as Arc<dyn DiscordApi>)
    }
}

struct Env {
    _dir: tempfile::TempDir,
    clock: Arc<ManualClock>,
    scheduler: Scheduler,
    directory: Arc<AgentDirectory>,
    discord: Arc<FakeDiscord>,
    foreign_discord: Arc<FakeDiscord>,
    foreign: AgentSpec,
    cards: ProposalCards,
    events: broadcast::Receiver<ProposalEvent>,
}

fn alpha() -> AgentId {
    AgentId::new("alpha").unwrap()
}

fn start() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 3, 2, 3, 0, 0).unwrap()
}

/// Tenant T has `alpha` ("Alpha") bound to `ch-alpha`; another tenant has
/// its own `alpha` bound to `ch-foreign`. Each tenant has its own bot.
async fn env() -> Env {
    let mut a = agent_spec("alpha");
    a.name = "Alpha".into();
    let mut foreign = agent_spec("alpha");
    foreign.tenant_id = TenantId::random();
    foreign.key = AgentKey::derive(foreign.tenant_id, &foreign.id);
    let agents = vec![a.clone(), foreign.clone()];
    let store = Store::open_in_memory().await.unwrap();
    agents_store::testing::register_test_agents(&store, &agents)
        .await
        .unwrap();
    for (spec, ch) in [(&a, "ch-alpha"), (&foreign, "ch-foreign")] {
        store
            .tenant(spec.tenant_id)
            .bind_channel(FakeChannel::KIND, ch, spec.key, ADMIN)
            .await
            .unwrap();
    }
    let dir = tempfile::tempdir().unwrap();
    let directory = Arc::new(
        AgentDirectory::load(
            store.clone(),
            DirectoryConfig {
                data_dir: dir.path().to_path_buf(),
                default_resources: agents_core::config::LimitsConfig::default().resources,
            },
        )
        .await
        .unwrap(),
    );
    let clock = Arc::new(ManualClock::new(start()));
    let scheduler = Scheduler::new(SchedulerDeps {
        store,
        runner: Arc::new(NoRunner),
        channels: Arc::new(SharedChannels::new(vec![Arc::new(FakeChannel::default())])),
        agents: Arc::new(agents_scheduler::StaticAgents::new(agents)),
        clock: clock.clone(),
        gate: Arc::new(agents_scheduler::AllowAll),
        settings: SchedulerSettings {
            tick_interval: StdDuration::from_secs(15),
            min_interval: StdDuration::from_secs(600),
            catch_up_window: StdDuration::from_secs(3600),
            run_timeout: StdDuration::from_secs(5),
        },
    });
    let discord = Arc::new(FakeDiscord::default());
    let foreign_discord = Arc::new(FakeDiscord::default());
    let mut apis = Apis::default();
    apis.0.insert(TEST_TENANT_ID, discord.clone());
    apis.0.insert(foreign.tenant_id, foreign_discord.clone());
    let cards = ProposalCards::new(scheduler.clone(), directory.clone(), Arc::new(apis));
    let events = scheduler.proposal_events();
    Env {
        _dir: dir,
        clock,
        scheduler,
        directory,
        discord,
        foreign_discord,
        foreign,
        cards,
        events,
    }
}

impl Env {
    fn svc(&self) -> ScheduleService {
        self.scheduler.service(TEST_TENANT_ID)
    }

    /// Alice asks `alpha` for a daily schedule in thread `thread-9`; the
    /// card is posted like the chat path does.
    async fn propose(&self) -> ScheduleProposal {
        let p = self
            .svc()
            .propose(
                &alpha(),
                &Actor::Agent {
                    run_id: "run-1".into(),
                    requester: ALICE.into(),
                },
                ScheduleChange::Create(ScheduleDraftInput {
                    cron: "0 9 * * *".into(),
                    timezone: "Asia/Taipei".into(),
                    prompt: "Summarize yesterday's todos".into(),
                    delivery: ScheduleDelivery::channel(FakeChannel::KIND, "ch-alpha"),
                }),
                ProposalOrigin {
                    guild_id: Some(GUILD.into()),
                    channel_id: Some("ch-alpha".into()),
                    thread_id: Some(THREAD.into()),
                    channel_kind: None,
                },
            )
            .await
            .unwrap();
        self.cards.post(&p).await.unwrap();
        self.svc().proposal(p.id).await.unwrap()
    }

    /// The card buttons of the bot of `tenant`.
    fn buttons(&self, tenant: TenantId) -> ProposalButtons {
        let access = Arc::new(AccessPolicy::new(&AccessLists {
            allowed_guilds: vec![GUILD.into()],
            admin_user_ids: vec![ADMIN.into()],
            admin_role_ids: vec!["77".into()],
        }));
        let decisions = Arc::new(TenantProposals::new(
            self.scheduler.service(tenant),
            self.directory.clone(),
        ));
        ProposalButtons::new(access, decisions)
    }

    async fn next_event(&mut self) -> ProposalEvent {
        tokio::time::timeout(StdDuration::from_secs(5), self.events.recv())
            .await
            .expect("an event")
            .expect("open channel")
    }
}

fn press(p: &ScheduleProposal, user: &str, action: ButtonAction) -> ButtonPress {
    ButtonPress {
        guild_id: Some(GUILD.into()),
        channel_id: THREAD.into(),
        message_id: p.card_message_id.clone().expect("card posted"),
        user_id: user.into(),
        role_ids: Vec::new(),
        custom_id: proposals::custom_id(&p.id.to_string(), action),
    }
}

#[tokio::test]
async fn card_is_posted_in_the_origin_thread_and_remembered() {
    let env = env().await;
    let p = env.propose().await;
    assert_eq!(p.card_message_id.as_deref(), Some("card-1"));
    assert_eq!(env.discord.calls(), vec![format!("card {THREAD} card-1")]);
    assert!(env.foreign_discord.calls().is_empty());
    let card = env.discord.last_card();
    assert_eq!(card.title, "Schedule proposal: new schedule");
    assert!(card.description.contains("Summarize yesterday's todos"));
    assert_eq!(card.field("Cron"), Some("`0 9 * * *`"));
    assert_eq!(card.field("Time zone"), Some("Asia/Taipei"));
    assert_eq!(card.field("Agent"), Some("`alpha` (Alpha)"));
    assert_eq!(
        card.field("Requested by"),
        Some(format!("<@{ALICE}>").as_str())
    );
    assert!(card.field("Delivery").unwrap().contains("ch-alpha"));
    assert!(
        card.field("Next run")
            .unwrap()
            .contains("09:00 (Asia/Taipei)")
    );
    assert_eq!(card.buttons.len(), 2);
}

#[tokio::test]
async fn non_admin_press_changes_nothing() {
    let env = env().await;
    let p = env.propose().await;
    let out = env
        .buttons(TEST_TENANT_ID)
        .handle(&press(&p, ALICE, ButtonAction::Approve))
        .await;
    assert_eq!(out, ButtonResponse::Notice(proposals::NO_PERMISSION.into()));
    let after = env.svc().proposal(p.id).await.unwrap();
    assert_eq!(after.status, ProposalStatus::Pending);
    assert!(env.svc().list(&alpha()).await.unwrap().is_empty());
}

#[tokio::test]
async fn admin_approves_in_the_thread() {
    let mut env = env().await;
    let p = env.propose().await;
    let out = env
        .buttons(TEST_TENANT_ID)
        .handle(&press(&p, ADMIN, ButtonAction::Approve))
        .await;
    let ButtonResponse::UpdateCard { card, .. } = out else {
        panic!("{out:?}")
    };
    assert!(card.buttons.is_empty());
    let status = card.field("Status").unwrap();
    assert!(
        status.starts_with(&format!("Approved by <@{ADMIN}>")),
        "{status}"
    );
    assert!(
        card.field("Next run")
            .unwrap()
            .contains("09:00 (Asia/Taipei)")
    );
    assert_eq!(env.svc().list(&alpha()).await.unwrap().len(), 1);

    // The decision is broadcast as a Discord decision: nothing more to show.
    let ev = env.next_event().await;
    assert_eq!(ev.source, DecisionSource::Discord);
    let before = env.discord.calls();
    env.cards.on_event(&ev).await;
    assert_eq!(env.discord.calls(), before);

    // Pressing again: already decided, the card shows the final state.
    let p = env.svc().proposal(p.id).await.unwrap();
    let out = env
        .buttons(TEST_TENANT_ID)
        .handle(&press(&p, ADMIN, ButtonAction::Reject))
        .await;
    let ButtonResponse::NoticeAndCard { notice, card } = out else {
        panic!("{out:?}")
    };
    assert!(notice.contains("already approved"), "{notice}");
    assert!(card.buttons.is_empty());
    assert_eq!(env.svc().list(&alpha()).await.unwrap().len(), 1);
}

#[tokio::test]
async fn admin_rejects_in_the_thread() {
    let env = env().await;
    let p = env.propose().await;
    let out = env
        .buttons(TEST_TENANT_ID)
        .handle(&press(&p, ADMIN, ButtonAction::Reject))
        .await;
    let ButtonResponse::UpdateCard { card, .. } = out else {
        panic!("{out:?}")
    };
    assert!(
        card.field("Status")
            .unwrap()
            .starts_with(&format!("Rejected by <@{ADMIN}>"))
    );
    let after = env.svc().proposal(p.id).await.unwrap();
    assert_eq!(after.status, ProposalStatus::Rejected);
    assert!(env.svc().list(&alpha()).await.unwrap().is_empty());
}

#[tokio::test]
async fn another_tenants_bot_cannot_see_or_decide_the_proposal() {
    let env = env().await;
    let p = env.propose().await;
    let out = env
        .buttons(env.foreign.tenant_id)
        .handle(&press(&p, ADMIN, ButtonAction::Approve))
        .await;
    assert_eq!(
        out,
        ButtonResponse::Notice(proposals::PROPOSAL_NOT_FOUND.into())
    );
    let after = env.svc().proposal(p.id).await.unwrap();
    assert_eq!(after.status, ProposalStatus::Pending);
}

#[tokio::test]
async fn console_approval_updates_card_and_replies_in_thread() {
    let mut env = env().await;
    let p = env.propose().await;
    env.svc()
        .approve(p.id, ADMIN, DecisionSource::Console)
        .await
        .unwrap();
    let ev = env.next_event().await;
    assert_eq!(ev.source, DecisionSource::Console);
    env.cards.on_event(&ev).await;
    let calls = env.discord.calls();
    assert_eq!(calls[1], format!("edit {THREAD} card-1"), "{calls:?}");
    assert!(
        calls[2].starts_with(&format!(
            "reply {THREAD} card-1 This schedule proposal was approved by <@{ADMIN}> in the console. Next run:"
        )),
        "{calls:?}"
    );
    let card = env.discord.last_card();
    assert!(card.buttons.is_empty());
    assert!(
        card.field("Status")
            .unwrap()
            .starts_with(&format!("Approved by <@{ADMIN}>"))
    );

    // A press on the stale card afterwards reports the final state.
    let p = env.svc().proposal(p.id).await.unwrap();
    let out = env
        .buttons(TEST_TENANT_ID)
        .handle(&press(&p, ADMIN, ButtonAction::Approve))
        .await;
    let ButtonResponse::NoticeAndCard { notice, card } = out else {
        panic!("{out:?}")
    };
    assert!(notice.contains("already approved"), "{notice}");
    assert!(card.buttons.is_empty());
    assert_eq!(env.svc().list(&alpha()).await.unwrap().len(), 1);
}

#[tokio::test]
async fn console_rejection_is_announced() {
    let mut env = env().await;
    let p = env.propose().await;
    env.svc()
        .reject(p.id, ADMIN, DecisionSource::Console)
        .await
        .unwrap();
    let ev = env.next_event().await;
    env.cards.on_event(&ev).await;
    let calls = env.discord.calls();
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert!(calls[2].contains("rejected by"), "{calls:?}");
}

#[tokio::test]
async fn expiry_updates_card_and_replies_through_the_running_loop() {
    let mut env = env().await;
    let p = env.propose().await;
    let events = env.scheduler.proposal_events();
    let cards = Arc::new(ProposalCards::new(
        env.scheduler.clone(),
        env.directory.clone(),
        Arc::new({
            let mut apis = Apis::default();
            apis.0.insert(TEST_TENANT_ID, env.discord.clone());
            apis
        }),
    ));
    let (stop, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(cards.run(events, async move {
        let _ = stop_rx.await;
    }));

    env.clock.advance(Duration::hours(25));
    env.scheduler.tick().await.unwrap();
    let ev = env.next_event().await;
    assert_eq!(ev.source, DecisionSource::Expiry);
    assert_eq!(ev.proposal.id, p.id);

    // Wait for the loop to show it.
    let deadline = tokio::time::Instant::now() + StdDuration::from_secs(5);
    while env.discord.calls().len() < 3 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(StdDuration::from_millis(10)).await;
    }
    let _ = stop.send(());
    task.await.unwrap();
    let calls = env.discord.calls();
    assert_eq!(calls[1], format!("edit {THREAD} card-1"), "{calls:?}");
    assert!(calls[2].contains("expired"), "{calls:?}");
    let card = env.discord.last_card();
    assert!(card.buttons.is_empty());
    assert!(card.field("Status").unwrap().starts_with("Expired"));

    // A press after expiry reports it.
    let p = env.svc().proposal(p.id).await.unwrap();
    let out = env
        .buttons(TEST_TENANT_ID)
        .handle(&press(&p, ADMIN, ButtonAction::Approve))
        .await;
    let ButtonResponse::NoticeAndCard { notice, .. } = out else {
        panic!("{out:?}")
    };
    assert!(notice.contains("expired"), "{notice}");
    assert!(env.svc().list(&alpha()).await.unwrap().is_empty());
}

#[tokio::test]
async fn press_on_an_overdue_proposal_expires_it() {
    let env = env().await;
    let p = env.propose().await;
    env.clock.advance(Duration::hours(25));
    let out = env
        .buttons(TEST_TENANT_ID)
        .handle(&press(&p, ADMIN, ButtonAction::Approve))
        .await;
    let ButtonResponse::NoticeAndCard { notice, card } = out else {
        panic!("{out:?}")
    };
    assert!(notice.contains("expired"), "{notice}");
    assert!(card.field("Status").unwrap().starts_with("Expired"));
    assert!(env.svc().list(&alpha()).await.unwrap().is_empty());
}

#[tokio::test]
async fn decision_without_a_connected_bot_is_only_logged() {
    let mut env = env().await;
    let p = env.propose().await;
    let cards = ProposalCards::new(
        env.scheduler.clone(),
        env.directory.clone(),
        Arc::new(Apis::default()),
    );
    env.svc()
        .reject(p.id, ADMIN, DecisionSource::Console)
        .await
        .unwrap();
    let ev = env.next_event().await;
    cards.on_event(&ev).await;
    assert_eq!(env.discord.calls().len(), 1);
    // Posting without a bot fails and stores nothing.
    let err = cards.post(&p).await.unwrap_err();
    assert!(err.contains("not connected"), "{err}");
}
