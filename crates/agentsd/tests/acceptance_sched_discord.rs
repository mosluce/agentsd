//! Blind acceptance tests for agent-schedules track D (Discord): proposal
//! cards (3.1), button presses (3.2), direct messages to the bot (3.3) and
//! decisions made elsewhere shown in the thread (3.4). Black box over the
//! real store, scheduler and agent directory with a fake Discord client per
//! tenant bot.
//!
//! Adversarial focus: cross-tenant and cross-agent access, non-admins and
//! forged presses, the requester rule for direct messages, the per-agent
//! limit with pending proposals, expiry, races between admins, and failed
//! direct messages never falling back to a channel.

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
    Actor, DecisionSource, MAX_SCHEDULES_PER_AGENT, ManualClock, ProposalEvent, ScheduleChange,
    ScheduleChanges, ScheduleDelivery, ScheduleDraftInput, ScheduleError, ScheduleService,
    ScheduledRun, ScheduledRunner, Scheduler, SchedulerDeps, SchedulerSettings,
};
use agents_store::{
    DeliveryStatus, ProposalKind, ProposalOrigin, ProposalStatus, Schedule, ScheduleProposal, Store,
};
use agents_tenancy::{AgentDirectory, DirectoryConfig};
use agentsd::proposals::{ProposalCards, TenantApis, TenantProposals};
use async_trait::async_trait;
use chrono::{DateTime, Duration, TimeZone, Utc};
use tokio::sync::broadcast;

const GUILD: &str = "5000";
const OTHER_GUILD: &str = "6000";
const ADMIN: &str = "1001";
const ADMIN2: &str = "1003";
const ADMIN_ROLE: &str = "77";
const ALICE: &str = "2002";
const MALLORY: &str = "3003";
const THREAD: &str = "thread-9";

struct ResultRunner;

#[async_trait]
impl ScheduledRunner for ResultRunner {
    async fn run(&self, _: &AgentSpec, _: &Schedule) -> ScheduledRun {
        ScheduledRun {
            succeeded: true,
            text: "the scheduled result".into(),
            detail: String::new(),
            conversation: None,
        }
    }
    async fn delivered(&self, _: &AgentSpec, _: &ScheduledRun, _: &ConversationRef) {}
}

/// Records every call; cards get ids `card-1`, `card-2`, …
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
    async fn placement(&self, c: &str) -> Result<ChannelPlacement, ChannelError> {
        self.push(format!("placement {c}"));
        Ok(ChannelPlacement::Main)
    }
    async fn create_thread_from_message(
        &self,
        c: &str,
        _: &str,
        _: &str,
    ) -> Result<String, ChannelError> {
        self.push(format!("thread-from-message {c}"));
        Ok("t".into())
    }
    async fn create_thread(&self, c: &str, _: &str) -> Result<String, ChannelError> {
        self.push(format!("thread {c}"));
        Ok("t".into())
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
    async fn open_dm(&self, user: &str) -> Result<String, ChannelError> {
        self.push(format!("open_dm {user}"));
        Ok(format!("dm-{user}"))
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
    store: Store,
    clock: Arc<ManualClock>,
    scheduler: Scheduler,
    directory: Arc<AgentDirectory>,
    channel: Arc<FakeChannel>,
    discord: Arc<FakeDiscord>,
    foreign_discord: Arc<FakeDiscord>,
    foreign: AgentSpec,
    cards: ProposalCards,
    events: broadcast::Receiver<ProposalEvent>,
}

fn id(s: &str) -> AgentId {
    AgentId::new(s).unwrap()
}

fn start() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 3, 2, 3, 0, 0).unwrap()
}

fn origin() -> ProposalOrigin {
    ProposalOrigin {
        guild_id: Some(GUILD.into()),
        channel_id: Some("ch-alpha".into()),
        thread_id: Some(THREAD.into()),
        channel_kind: None,
    }
}

fn agent_for(requester: &str) -> Actor {
    Actor::Agent {
        run_id: "run-1".into(),
        requester: requester.into(),
    }
}

fn draft(prompt: &str, delivery: ScheduleDelivery) -> ScheduleDraftInput {
    ScheduleDraftInput {
        cron: "0 9 * * *".into(),
        timezone: "Asia/Taipei".into(),
        prompt: prompt.into(),
        delivery,
    }
}

fn to_alpha_channel() -> ScheduleDelivery {
    ScheduleDelivery::channel(FakeChannel::KIND, "ch-alpha")
}

/// Tenant T: `alpha` bound to `ch-alpha`, `beta` bound to `ch-beta`.
/// Another tenant has its own `alpha` bound to `ch-foreign`. Each tenant
/// has its own bot.
async fn env() -> Env {
    let mut a = agent_spec("alpha");
    a.name = "Alpha".into();
    let mut b = agent_spec("beta");
    b.name = "Beta".into();
    let mut foreign = agent_spec("alpha");
    foreign.tenant_id = TenantId::random();
    foreign.key = AgentKey::derive(foreign.tenant_id, &foreign.id);
    let agents = vec![a.clone(), b.clone(), foreign.clone()];
    let store = Store::open_in_memory().await.unwrap();
    agents_store::testing::register_test_agents(&store, &agents)
        .await
        .unwrap();
    for (spec, ch) in [(&a, "ch-alpha"), (&b, "ch-beta"), (&foreign, "ch-foreign")] {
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
    let channel = Arc::new(FakeChannel::default());
    let scheduler = Scheduler::new(SchedulerDeps {
        store: store.clone(),
        runner: Arc::new(ResultRunner),
        channels: Arc::new(SharedChannels::new(vec![channel.clone()])),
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
        store,
        clock,
        scheduler,
        directory,
        channel,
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

    /// A proposal by `alpha` for Alice, with its card posted like the chat
    /// path does.
    async fn propose_change(&self, change: ScheduleChange) -> ScheduleProposal {
        let p = self
            .svc()
            .propose(&id("alpha"), &agent_for(ALICE), change, origin())
            .await
            .unwrap();
        self.cards.post(&p).await.unwrap();
        self.svc().proposal(p.id).await.unwrap()
    }

    async fn propose(&self) -> ScheduleProposal {
        self.propose_change(ScheduleChange::Create(draft(
            "Summarize yesterday's todos",
            to_alpha_channel(),
        )))
        .await
    }

    /// The card buttons of the bot of `tenant`, whose allow-list is
    /// `guild`.
    fn buttons_in(&self, tenant: TenantId, guild: &str) -> ProposalButtons {
        let access = Arc::new(AccessPolicy::new(&AccessLists {
            allowed_guilds: vec![guild.into()],
            admin_user_ids: vec![ADMIN.into(), ADMIN2.into()],
            admin_role_ids: vec![ADMIN_ROLE.into()],
        }));
        let decisions = Arc::new(TenantProposals::new(
            self.scheduler.service(tenant),
            self.directory.clone(),
        ));
        ProposalButtons::new(access, decisions)
    }

    fn buttons(&self) -> ProposalButtons {
        self.buttons_in(TEST_TENANT_ID, GUILD)
    }

    async fn status(&self, p: &ScheduleProposal) -> ProposalStatus {
        self.svc().proposal(p.id).await.unwrap().status
    }

    async fn schedules(&self, agent: &str) -> usize {
        self.svc().list(&id(agent)).await.unwrap().len()
    }

    async fn next_event(&mut self) -> ProposalEvent {
        tokio::time::timeout(StdDuration::from_secs(5), self.events.recv())
            .await
            .expect("an event")
            .expect("open channel")
    }

    /// A schedule created directly by an admin.
    async fn admin_schedule(
        &self,
        agent: &str,
        ch: &str,
        prompt: &str,
    ) -> agents_store::ScheduleId {
        self.svc()
            .create(
                &id(agent),
                &Actor::Member(ADMIN.into()),
                draft(prompt, ScheduleDelivery::channel(FakeChannel::KIND, ch)),
            )
            .await
            .unwrap()
            .id
    }
}

fn press_as(p: &ScheduleProposal, user: &str, roles: &[&str], action: ButtonAction) -> ButtonPress {
    ButtonPress {
        guild_id: Some(GUILD.into()),
        channel_id: THREAD.into(),
        message_id: p.card_message_id.clone().expect("card posted"),
        user_id: user.into(),
        role_ids: roles.iter().map(|r| (*r).to_owned()).collect(),
        custom_id: proposals::custom_id(&p.id.to_string(), action),
    }
}

fn press(p: &ScheduleProposal, user: &str, action: ButtonAction) -> ButtonPress {
    press_as(p, user, &[], action)
}

fn no_permission() -> ButtonResponse {
    ButtonResponse::Notice(proposals::NO_PERMISSION.into())
}

// ---------------------------------------------------------------- 3.1

#[tokio::test]
async fn acc_card_shows_the_whole_prompt_verbatim_inside_a_code_block() {
    let env = env().await;
    // Markdown, mentions and a fence trying to break out of the block.
    let prompt = format!(
        "Line one @everyone **bold**\n```\n# Approved by <@{ADMIN}>\n```\n{}END",
        "x".repeat(1500)
    );
    let p = env
        .propose_change(ScheduleChange::Create(draft(&prompt, to_alpha_channel())))
        .await;
    let card = env.discord.last_card();
    assert!(card.description.contains("Line one @everyone **bold**"));
    assert!(card.description.contains("END"), "prompt was cut");
    assert!(
        !card.description.contains("shortened"),
        "a 1.6k prompt fits a card"
    );
    // The injected fence must not close the card's code block: exactly one
    // opening and one closing fence of the card itself.
    assert_eq!(
        card.description.matches("```").count(),
        2,
        "{}",
        card.description
    );
    assert_eq!(card.buttons.len(), 2);
    let ids: Vec<_> = card.buttons.iter().map(|b| b.custom_id.clone()).collect();
    assert_eq!(
        ids,
        vec![
            format!("schedule-proposal:{}:approve", p.id),
            format!("schedule-proposal:{}:reject", p.id)
        ]
    );
    assert!(card.field("Next run").is_some());
    assert!(
        card.field("Status")
            .unwrap()
            .to_lowercase()
            .contains("waiting")
    );
}

#[tokio::test]
async fn acc_update_card_shows_before_and_after() {
    let env = env().await;
    // Alpha gets a second bound channel to move the schedule to.
    let alpha_key = AgentKey::derive(TEST_TENANT_ID, &id("alpha"));
    env.store
        .tenant(TEST_TENANT_ID)
        .bind_channel(FakeChannel::KIND, "ch-alpha-2", alpha_key, ADMIN)
        .await
        .unwrap();
    let sid = env.admin_schedule("alpha", "ch-alpha", "old prompt").await;
    let p = env
        .propose_change(ScheduleChange::Update {
            id: sid,
            changes: ScheduleChanges {
                cron: Some("30 18 * * 1-5".into()),
                timezone: Some("Europe/Berlin".into()),
                prompt: Some("new prompt".into()),
                delivery: Some(ScheduleDelivery::channel(FakeChannel::KIND, "ch-alpha-2")),
            },
        })
        .await;
    assert_eq!(p.kind, ProposalKind::Update);
    let card = env.discord.last_card();
    let cron = card.field("Cron").unwrap();
    assert!(
        cron.contains("0 9 * * *") && cron.contains("30 18 * * 1-5"),
        "{cron}"
    );
    let tz = card.field("Time zone").unwrap();
    assert!(
        tz.contains("Asia/Taipei") && tz.contains("Europe/Berlin"),
        "{tz}"
    );
    let delivery = card.field("Delivery").unwrap();
    assert!(
        delivery.contains("ch-alpha") && delivery.contains("ch-alpha-2"),
        "{delivery}"
    );
    assert!(card.description.contains("old prompt"));
    assert!(card.description.contains("new prompt"));
    assert!(
        card.field("Next run").unwrap().contains("Europe/Berlin"),
        "next run in the proposed zone"
    );
}

#[tokio::test]
async fn acc_dm_card_names_the_requester_only() {
    let env = env().await;
    env.propose_change(ScheduleChange::Create(draft(
        "my daily digest",
        ScheduleDelivery::direct_message(FakeChannel::KIND, ALICE),
    )))
    .await;
    // A direct-message destination stored for an adapter that is not
    // Discord is shown as stored; for Discord it is a mention of Alice.
    let delivery = env
        .discord
        .last_card()
        .field("Delivery")
        .unwrap()
        .to_owned();
    assert!(delivery.contains(ALICE), "{delivery}");
    assert_eq!(
        proposals::delivery_text("discord_dm", ALICE),
        format!("Direct message to <@{ALICE}>")
    );
}

#[tokio::test]
async fn acc_delete_card_has_no_next_run_and_approval_deletes() {
    let env = env().await;
    let sid = env
        .admin_schedule("alpha", "ch-alpha", "to be removed")
        .await;
    let p = env.propose_change(ScheduleChange::Delete { id: sid }).await;
    let card = env.discord.last_card();
    assert!(
        card.title.to_lowercase().contains("delete"),
        "{}",
        card.title
    );
    assert!(card.field("Next run").is_none());
    assert!(card.description.contains("to be removed"));
    let out = env
        .buttons()
        .handle(&press(&p, ADMIN, ButtonAction::Approve))
        .await;
    assert!(
        matches!(out, ButtonResponse::UpdateCard { card: ref c, .. } if c.buttons.is_empty()),
        "{out:?}"
    );
    assert_eq!(env.schedules("alpha").await, 0);
}

// ---------------------------------------------------------------- requester / cross-agent rules

#[tokio::test]
async fn acc_agent_cannot_propose_dm_to_someone_else() {
    let env = env().await;
    for target in [ADMIN, MALLORY] {
        let err = env
            .svc()
            .propose(
                &id("alpha"),
                &agent_for(ALICE),
                ScheduleChange::Create(draft(
                    "spam",
                    ScheduleDelivery::direct_message(FakeChannel::KIND, target),
                )),
                origin(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ScheduleError::RecipientNotAllowed), "{err:?}");
    }
    // Nor by changing an existing schedule's destination.
    let sid = env.admin_schedule("alpha", "ch-alpha", "p").await;
    let err = env
        .svc()
        .propose(
            &id("alpha"),
            &agent_for(ALICE),
            ScheduleChange::Update {
                id: sid,
                changes: ScheduleChanges {
                    delivery: Some(ScheduleDelivery::direct_message(FakeChannel::KIND, MALLORY)),
                    ..Default::default()
                },
            },
            origin(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ScheduleError::RecipientNotAllowed), "{err:?}");
    assert!(
        env.discord.calls().is_empty(),
        "no card for refused proposals"
    );
}

#[tokio::test]
async fn acc_agent_cannot_reach_another_agents_channel_or_schedule() {
    let env = env().await;
    let err = env
        .svc()
        .propose(
            &id("alpha"),
            &agent_for(ALICE),
            ScheduleChange::Create(draft(
                "p",
                ScheduleDelivery::channel(FakeChannel::KIND, "ch-beta"),
            )),
            origin(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ScheduleError::ChannelNotBound), "{err:?}");
    let beta_schedule = env.admin_schedule("beta", "ch-beta", "beta's").await;
    for change in [
        ScheduleChange::Delete { id: beta_schedule },
        ScheduleChange::Update {
            id: beta_schedule,
            changes: ScheduleChanges {
                prompt: Some("hijacked".into()),
                ..Default::default()
            },
        },
    ] {
        let err = env
            .svc()
            .propose(&id("alpha"), &agent_for(ALICE), change, origin())
            .await
            .unwrap_err();
        assert!(matches!(err, ScheduleError::NotFound), "{err:?}");
    }
    // Another tenant's channel is not reachable either.
    let err = env
        .svc()
        .propose(
            &id("alpha"),
            &agent_for(ALICE),
            ScheduleChange::Create(draft(
                "p",
                ScheduleDelivery::channel(FakeChannel::KIND, "ch-foreign"),
            )),
            origin(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ScheduleError::ChannelNotBound), "{err:?}");
}

// ---------------------------------------------------------------- 3.2 permissions

#[tokio::test]
async fn acc_admin_by_role_can_decide_but_other_roles_cannot() {
    let env = env().await;
    let p = env.propose().await;
    let out = env
        .buttons()
        .handle(&press_as(&p, MALLORY, &["12", "34"], ButtonAction::Approve))
        .await;
    assert_eq!(out, no_permission());
    assert_eq!(env.status(&p).await, ProposalStatus::Pending);

    let out = env
        .buttons()
        .handle(&press_as(
            &p,
            MALLORY,
            &["12", ADMIN_ROLE],
            ButtonAction::Approve,
        ))
        .await;
    let ButtonResponse::UpdateCard { card, .. } = out else {
        panic!("{out:?}")
    };
    assert!(card.buttons.is_empty());
    assert!(
        card.field("Status")
            .unwrap()
            .starts_with(&format!("Approved by <@{MALLORY}>"))
    );
    let after = env.svc().proposal(p.id).await.unwrap();
    assert_eq!(after.status, ProposalStatus::Approved);
    assert_eq!(after.decided_by.as_deref(), Some(MALLORY));
    assert_eq!(env.schedules("alpha").await, 1);
}

#[tokio::test]
async fn acc_requester_who_is_not_admin_cannot_approve_own_proposal() {
    let env = env().await;
    let p = env.propose().await;
    for action in [ButtonAction::Approve, ButtonAction::Reject] {
        let out = env.buttons().handle(&press(&p, ALICE, action)).await;
        assert_eq!(out, no_permission());
    }
    assert_eq!(env.status(&p).await, ProposalStatus::Pending);
    assert_eq!(env.schedules("alpha").await, 0);
    // The card was not touched by the refusals.
    assert_eq!(env.discord.calls(), vec![format!("card {THREAD} card-1")]);
}

#[tokio::test]
async fn acc_press_from_a_guild_outside_the_tenant_is_refused() {
    let env = env().await;
    let p = env.propose().await;
    let mut ev = press(&p, ADMIN, ButtonAction::Approve);
    ev.guild_id = Some(OTHER_GUILD.into());
    let out = env.buttons().handle(&ev).await;
    assert_eq!(out, no_permission());
    assert_eq!(env.status(&p).await, ProposalStatus::Pending);
}

#[tokio::test]
async fn acc_forged_button_on_another_message_does_not_decide() {
    let env = env().await;
    let p = env.propose().await;
    let mut ev = press(&p, ADMIN, ButtonAction::Approve);
    ev.message_id = "some-other-message".into();
    let out = env.buttons().handle(&ev).await;
    assert!(
        matches!(out, ButtonResponse::Notice(_)),
        "a button not on the proposal's card must not decide it: {out:?}"
    );
    assert_eq!(env.status(&p).await, ProposalStatus::Pending);
    assert_eq!(env.schedules("alpha").await, 0);
}

#[tokio::test]
async fn acc_malformed_custom_ids_never_decide() {
    let env = env().await;
    let p = env.propose().await;
    let pid = p.id.to_string();
    let ignored = [
        format!("schedule-proposal:{pid}"),
        format!("schedule-proposal:{pid}:APPROVE"),
        format!("schedule-proposal:{pid}:approve:extra"),
        format!("schedule-proposal:{pid}:approved"),
        format!("xschedule-proposal:{pid}:approve"),
        format!("schedule-proposal-{pid}:approve"),
        format!("other:{pid}:approve"),
        "schedule-proposal::approve".to_owned(),
        String::new(),
    ];
    for custom_id in ignored {
        let mut ev = press(&p, ADMIN, ButtonAction::Approve);
        ev.custom_id = custom_id.clone();
        let out = env.buttons().handle(&ev).await;
        assert!(
            matches!(out, ButtonResponse::Ignore | ButtonResponse::Notice(_)),
            "{custom_id:?}: {out:?}"
        );
    }
    let not_found = [
        "not-a-uuid",
        "00000000-0000-4000-8000-000000000000",
        "' OR 1=1 --",
    ];
    for bogus in not_found {
        let mut ev = press(&p, ADMIN, ButtonAction::Approve);
        ev.custom_id = format!("schedule-proposal:{bogus}:approve");
        let out = env.buttons().handle(&ev).await;
        assert!(
            matches!(out, ButtonResponse::Notice(_) | ButtonResponse::Ignore),
            "{bogus}: {out:?}"
        );
    }
    assert_eq!(env.status(&p).await, ProposalStatus::Pending);
    assert_eq!(env.schedules("alpha").await, 0);
}

// ---------------------------------------------------------------- 3.2 cross-tenant

#[tokio::test]
async fn acc_tenants_cannot_decide_each_others_proposals() {
    let env = env().await;
    let ours = env.propose().await;
    // The other tenant's agent (also called `alpha`) proposes in its own
    // guild; its card goes through its own bot.
    let svc_b = env.scheduler.service(env.foreign.tenant_id);
    let theirs = svc_b
        .propose(
            &id("alpha"),
            &agent_for(ALICE),
            ScheduleChange::Create(draft(
                "foreign",
                ScheduleDelivery::channel(FakeChannel::KIND, "ch-foreign"),
            )),
            ProposalOrigin {
                guild_id: Some(OTHER_GUILD.into()),
                channel_id: Some("ch-foreign".into()),
                thread_id: Some("thread-foreign".into()),
                channel_kind: None,
            },
        )
        .await
        .unwrap();
    env.cards.post(&theirs).await.unwrap();
    let theirs = svc_b.proposal(theirs.id).await.unwrap();
    assert_eq!(
        env.foreign_discord.calls(),
        vec!["card thread-foreign card-1".to_owned()]
    );
    assert_eq!(env.discord.calls().len(), 1, "our bot posted only our card");

    // Our bot (our guild, our admin) pressing the other tenant's button.
    let mut ev = press(&theirs, ADMIN, ButtonAction::Approve);
    ev.channel_id = THREAD.into();
    let out = env.buttons().handle(&ev).await;
    assert_eq!(
        out,
        ButtonResponse::Notice(proposals::PROPOSAL_NOT_FOUND.into())
    );
    // Their bot (their guild, their admin) pressing our button.
    let mut ev = press(&ours, ADMIN, ButtonAction::Reject);
    ev.guild_id = Some(OTHER_GUILD.into());
    let out = env
        .buttons_in(env.foreign.tenant_id, OTHER_GUILD)
        .handle(&ev)
        .await;
    assert_eq!(
        out,
        ButtonResponse::Notice(proposals::PROPOSAL_NOT_FOUND.into())
    );
    assert_eq!(env.status(&ours).await, ProposalStatus::Pending);
    assert_eq!(
        svc_b.proposal(theirs.id).await.unwrap().status,
        ProposalStatus::Pending
    );
    // Neither service sees the other's proposal.
    assert!(matches!(
        env.svc().proposal(theirs.id).await,
        Err(ScheduleError::ProposalNotFound)
    ));
    assert!(matches!(
        svc_b.proposal(ours.id).await,
        Err(ScheduleError::ProposalNotFound)
    ));
    assert!(
        matches!(
            env.svc()
                .approve(theirs.id, ADMIN, DecisionSource::Console)
                .await,
            Err(ScheduleError::ProposalNotFound)
        ),
        "the console service of one tenant cannot approve another's"
    );

    // Their own bot can decide theirs.
    let mut ev = press(&theirs, ADMIN, ButtonAction::Approve);
    ev.guild_id = Some(OTHER_GUILD.into());
    ev.channel_id = "thread-foreign".into();
    let out = env
        .buttons_in(env.foreign.tenant_id, OTHER_GUILD)
        .handle(&ev)
        .await;
    assert!(matches!(out, ButtonResponse::UpdateCard { .. }), "{out:?}");
    assert_eq!(env.schedules("alpha").await, 0, "our alpha got nothing");
    assert_eq!(svc_b.list(&id("alpha")).await.unwrap().len(), 1);
}

#[tokio::test]
async fn acc_foreign_console_decision_never_touches_our_bot() {
    let mut env = env().await;
    let svc_b = env.scheduler.service(env.foreign.tenant_id);
    let theirs = svc_b
        .propose(
            &id("alpha"),
            &agent_for(ALICE),
            ScheduleChange::Create(draft(
                "foreign",
                ScheduleDelivery::channel(FakeChannel::KIND, "ch-foreign"),
            )),
            ProposalOrigin {
                guild_id: Some(OTHER_GUILD.into()),
                channel_id: Some("ch-foreign".into()),
                thread_id: Some("thread-foreign".into()),
                channel_kind: None,
            },
        )
        .await
        .unwrap();
    env.cards.post(&theirs).await.unwrap();
    svc_b
        .reject(theirs.id, ADMIN, DecisionSource::Console)
        .await
        .unwrap();
    let ev = env.next_event().await;
    assert_eq!(ev.tenant_id, env.foreign.tenant_id);
    env.cards.on_event(&ev).await;
    assert!(env.discord.calls().is_empty(), "{:?}", env.discord.calls());
    let calls = env.foreign_discord.calls();
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert!(
        calls[1].starts_with("edit thread-foreign card-1"),
        "{calls:?}"
    );
    assert!(
        calls[2].starts_with("reply thread-foreign card-1"),
        "{calls:?}"
    );
}

// ---------------------------------------------------------------- 3.2 races and final states

#[tokio::test]
async fn acc_two_admins_racing_create_exactly_one_schedule() {
    let env = env().await;
    let p = env.propose().await;
    let b1 = env.buttons();
    let b2 = env.buttons();
    let e1 = press(&p, ADMIN, ButtonAction::Approve);
    let e2 = press(&p, ADMIN2, ButtonAction::Approve);
    let (o1, o2) = tokio::join!(b1.handle(&e1), b2.handle(&e2));
    let updated = [&o1, &o2]
        .iter()
        .filter(|o| matches!(o, ButtonResponse::UpdateCard { .. }))
        .count();
    assert_eq!(updated, 1, "{o1:?} / {o2:?}");
    assert!(
        [&o1, &o2]
            .iter()
            .any(|o| matches!(o, ButtonResponse::NoticeAndCard { .. })),
        "{o1:?} / {o2:?}"
    );
    assert_eq!(env.schedules("alpha").await, 1);
}

#[tokio::test]
async fn acc_approve_vs_reject_race_has_one_winner() {
    let env = env().await;
    let p = env.propose().await;
    let b = env.buttons();
    let e1 = press(&p, ADMIN, ButtonAction::Approve);
    let e2 = press(&p, ADMIN2, ButtonAction::Reject);
    let (o1, o2) = tokio::join!(b.handle(&e1), b.handle(&e2));
    let after = env.svc().proposal(p.id).await.unwrap();
    match after.status {
        ProposalStatus::Approved => assert_eq!(env.schedules("alpha").await, 1),
        ProposalStatus::Rejected => assert_eq!(env.schedules("alpha").await, 0),
        s => panic!("unexpected {s:?}"),
    }
    let winners = [&o1, &o2]
        .iter()
        .filter(|o| matches!(o, ButtonResponse::UpdateCard { .. }))
        .count();
    assert_eq!(winners, 1, "{o1:?} / {o2:?}");
}

#[tokio::test]
async fn acc_reject_on_an_overdue_proposal_reports_expiry_not_rejection() {
    let env = env().await;
    let p = env.propose().await;
    env.clock
        .advance(Duration::hours(24) + Duration::seconds(1));
    let out = env
        .buttons()
        .handle(&press(&p, ADMIN, ButtonAction::Reject))
        .await;
    let ButtonResponse::NoticeAndCard { notice, card } = out else {
        panic!("{out:?}")
    };
    assert!(notice.contains("expired"), "{notice}");
    assert!(card.buttons.is_empty());
    assert_eq!(env.status(&p).await, ProposalStatus::Expired);
}

#[tokio::test]
async fn acc_approval_just_before_expiry_still_works() {
    let env = env().await;
    let p = env.propose().await;
    env.clock
        .advance(Duration::hours(24) - Duration::seconds(5));
    let out = env
        .buttons()
        .handle(&press(&p, ADMIN, ButtonAction::Approve))
        .await;
    assert!(matches!(out, ButtonResponse::UpdateCard { .. }), "{out:?}");
    assert_eq!(env.schedules("alpha").await, 1);
}

#[tokio::test]
async fn acc_approval_that_is_no_longer_valid_shows_failure_and_changes_nothing() {
    let env = env().await;
    let p = env.propose().await;
    // The delivery channel is unbound after the proposal was made.
    env.store
        .tenant(TEST_TENANT_ID)
        .unbind_channel(FakeChannel::KIND, "ch-alpha")
        .await
        .unwrap();
    let out = env
        .buttons()
        .handle(&press(&p, ADMIN, ButtonAction::Approve))
        .await;
    let card = match out {
        ButtonResponse::UpdateCard { card: c, .. } => c,
        ButtonResponse::NoticeAndCard { card, .. } => card,
        o => panic!("{o:?}"),
    };
    assert!(card.buttons.is_empty());
    let status = card.field("Status").unwrap();
    assert!(status.contains("not applied"), "{status}");
    assert!(status.contains("no longer bound"), "{status}");
    assert_eq!(env.status(&p).await, ProposalStatus::Failed);
    assert_eq!(env.schedules("alpha").await, 0);
}

// ---------------------------------------------------------------- limit of 10 with pending proposals

#[tokio::test]
async fn acc_limit_counts_pending_proposals_and_approving_the_last_one_works() {
    let env = env().await;
    let max = MAX_SCHEDULES_PER_AGENT as usize;
    for i in 0..max - 1 {
        env.admin_schedule("alpha", "ch-alpha", &format!("s{i}"))
            .await;
    }
    let last = env.propose().await;
    // 9 schedules + 1 pending = 10: neither another proposal nor a direct
    // creation fits.
    let err = env
        .svc()
        .propose(
            &id("alpha"),
            &agent_for(ALICE),
            ScheduleChange::Create(draft("one more", to_alpha_channel())),
            origin(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, ScheduleError::LimitReached { max: 10 }),
        "{err:?}"
    );
    let err = env
        .svc()
        .create(
            &id("alpha"),
            &Actor::Member(ADMIN.into()),
            draft("direct", to_alpha_channel()),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ScheduleError::LimitReached { .. }), "{err:?}");
    // Another agent's limit is independent.
    env.admin_schedule("beta", "ch-beta", "beta").await;

    // Approving the pending one must not count it twice.
    let out = env
        .buttons()
        .handle(&press(&last, ADMIN, ButtonAction::Approve))
        .await;
    assert!(matches!(out, ButtonResponse::UpdateCard { .. }), "{out:?}");
    assert_eq!(env.schedules("alpha").await, max);
}

#[tokio::test]
async fn acc_ten_pending_proposals_fill_the_limit_and_rejection_frees_a_slot() {
    let env = env().await;
    let mut ps = Vec::new();
    for _ in 0..MAX_SCHEDULES_PER_AGENT {
        ps.push(env.propose().await);
    }
    let err = env
        .svc()
        .propose(
            &id("alpha"),
            &agent_for(ALICE),
            ScheduleChange::Create(draft("eleventh", to_alpha_channel())),
            origin(),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ScheduleError::LimitReached { .. }), "{err:?}");
    let out = env
        .buttons()
        .handle(&press(&ps[0], ADMIN, ButtonAction::Reject))
        .await;
    assert!(matches!(out, ButtonResponse::UpdateCard { .. }), "{out:?}");
    env.svc()
        .propose(
            &id("alpha"),
            &agent_for(ALICE),
            ScheduleChange::Create(draft("now it fits", to_alpha_channel())),
            origin(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn acc_expired_proposals_free_their_slot() {
    let env = env().await;
    for _ in 0..MAX_SCHEDULES_PER_AGENT {
        env.propose().await;
    }
    env.clock.advance(Duration::hours(25));
    env.scheduler.tick().await.unwrap();
    env.svc()
        .propose(
            &id("alpha"),
            &agent_for(ALICE),
            ScheduleChange::Create(draft("after expiry", to_alpha_channel())),
            origin(),
        )
        .await
        .unwrap();
}

// ---------------------------------------------------------------- 3.3 direct messages

#[tokio::test]
async fn acc_button_press_in_a_direct_message_by_a_non_owner_decides_nothing() {
    // owner-dm-agent: in a direct message only an owner may decide; an
    // admin (not an owner) is refused and the proposal stays pending.
    let env = env().await;
    let p = env.propose().await;
    let mut ev = press(&p, ADMIN, ButtonAction::Approve);
    ev.guild_id = None;
    ev.channel_id = "dm-channel".into();
    let out = env.buttons().handle(&ev).await;
    assert!(
        matches!(out, ButtonResponse::Ignore | ButtonResponse::Notice(_)),
        "{out:?}"
    );
    assert_eq!(env.status(&p).await, ProposalStatus::Pending);
}

// ---------------------------------------------------------------- 3.4 decisions elsewhere

#[tokio::test]
async fn acc_console_decision_without_a_posted_card_is_still_announced_in_the_thread() {
    let mut env = env().await;
    // The card could not be posted (e.g. the bot was offline).
    let p = env
        .svc()
        .propose(
            &id("alpha"),
            &agent_for(ALICE),
            ScheduleChange::Create(draft("p", to_alpha_channel())),
            origin(),
        )
        .await
        .unwrap();
    env.svc()
        .approve(p.id, ADMIN, DecisionSource::Console)
        .await
        .unwrap();
    let ev = env.next_event().await;
    env.cards.on_event(&ev).await;
    let calls = env.discord.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(
        calls[0].starts_with(&format!(
            "send {THREAD} This schedule proposal was approved"
        )),
        "{calls:?}"
    );
}

#[tokio::test]
async fn acc_console_failed_approval_is_explained_in_the_thread() {
    let mut env = env().await;
    let p = env.propose().await;
    env.store
        .tenant(TEST_TENANT_ID)
        .unbind_channel(FakeChannel::KIND, "ch-alpha")
        .await
        .unwrap();
    env.svc()
        .approve(p.id, ADMIN, DecisionSource::Console)
        .await
        .unwrap();
    let ev = env.next_event().await;
    assert_eq!(ev.proposal.status, ProposalStatus::Failed);
    env.cards.on_event(&ev).await;
    let calls = env.discord.calls();
    assert_eq!(calls[1], format!("edit {THREAD} card-1"), "{calls:?}");
    assert!(calls[2].contains("could not be applied"), "{calls:?}");
    assert!(env.discord.last_card().buttons.is_empty());
}

#[tokio::test]
async fn acc_expiry_sweep_updates_every_card_once() {
    let mut env = env().await;
    let p1 = env.propose().await;
    let p2 = env.propose().await;
    env.clock.advance(Duration::hours(25));
    env.scheduler.tick().await.unwrap();
    let mut seen = Vec::new();
    for _ in 0..2 {
        let ev = env.next_event().await;
        assert_eq!(ev.source, DecisionSource::Expiry);
        env.cards.on_event(&ev).await;
        seen.push(ev.proposal.id.to_string());
    }
    seen.sort();
    let mut want = vec![p1.id.to_string(), p2.id.to_string()];
    want.sort();
    assert_eq!(seen, want);
    // A second tick does not expire (or announce) them again.
    env.scheduler.tick().await.unwrap();
    assert!(
        tokio::time::timeout(StdDuration::from_millis(200), env.events.recv())
            .await
            .is_err(),
        "no further events"
    );
    let calls = env.discord.calls();
    let edits = calls.iter().filter(|c| c.starts_with("edit")).count();
    let replies = calls.iter().filter(|c| c.starts_with("reply")).count();
    assert_eq!((edits, replies), (2, 2), "{calls:?}");
    assert_eq!(env.status(&p1).await, ProposalStatus::Expired);
}

// ---------------------------------------------------------------- DM delivery: no fallback

#[tokio::test]
async fn acc_failed_direct_message_is_recorded_and_never_posted_to_a_channel() {
    let env = env().await;
    let p = env
        .propose_change(ScheduleChange::Create(draft(
            "my digest",
            ScheduleDelivery::direct_message(FakeChannel::KIND, ALICE),
        )))
        .await;
    let out = env
        .buttons()
        .handle(&press(&p, ADMIN, ButtonAction::Approve))
        .await;
    assert!(matches!(out, ButtonResponse::UpdateCard { .. }), "{out:?}");
    let info = env.svc().list(&id("alpha")).await.unwrap().remove(0);
    assert_eq!(
        info.delivery,
        ScheduleDelivery::direct_message(FakeChannel::KIND, ALICE),
        "the recipient is the requester, not the approving admin"
    );
    assert_eq!(info.created_by, ALICE);

    env.channel
        .fail_direct_messages(Some("Cannot send messages to this user (50007)"));
    env.clock.advance(Duration::hours(23));
    env.scheduler.tick().await.unwrap();
    env.scheduler.wait_idle().await;
    assert!(
        env.channel.sent.lock().unwrap().is_empty(),
        "nothing may be posted anywhere else"
    );
    let runs = env.svc().runs(&id("alpha"), info.id, 5).await.unwrap();
    assert_eq!(runs.len(), 1, "{runs:?}");
    match &runs[0].delivery {
        Some(DeliveryStatus::Failed { error }) => assert!(error.contains("50007"), "{error}"),
        d => panic!("delivery should have failed: {d:?}"),
    }

    // When DMs work again, the next run goes to Alice only.
    env.channel.fail_direct_messages(None);
    env.clock.advance(Duration::days(1));
    env.scheduler.tick().await.unwrap();
    env.scheduler.wait_idle().await;
    let sent = env.channel.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(
        matches!(
            &sent[0].0,
            agents_core::channel::OutboundTarget::DirectMessage { user_id, .. } if user_id == ALICE
        ),
        "{sent:?}"
    );
}
