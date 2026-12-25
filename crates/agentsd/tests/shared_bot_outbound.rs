//! shared-discord-bot 2.7: outbound messages of a `shared` mode tenant go
//! through the platform shared bot — scheduled direct messages (with the
//! workspace name in front) and proposal card updates — while an `own`
//! tenant keeps using its own bot; the shared bot cannot reach a channel
//! outside the tenant's claimed guilds.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration as StdDuration;

use agents_channel_discord::{
    BackendError, BotApplications, BotConnection, BotConnector, BotRecord, BotRegistry, BotSession,
    BotSupervisor, ChannelPlacement, CurrentApplication, DiscordApi, ProposalCard, RestError,
    SharedBot, SharedSession, StoreResolver, StoreSharedClaims, SupervisorOptions,
};
use agents_core::channel::{
    ChannelError, ConversationRef, OutboundMessage, OutboundTarget, SharedChannels, TenantChannels,
};
use agents_core::testing::{FakeChannel, agent_spec};
use agents_core::{AgentId, AgentKey, AgentSpec, TenantId, TenantStatus};
use agents_scheduler::{
    Actor, DecisionSource, ManualClock, ScheduleChange, ScheduleDelivery, ScheduleDraftInput,
    ScheduledRun, ScheduledRunner, Scheduler, SchedulerDeps, SchedulerSettings,
};
use agents_store::{BotStatus, ProposalOrigin, Schedule, SecretString, Store};
use agents_tenancy::{AgentDirectory, DirectoryConfig};
use agentsd::platform::{BotChannels, workspace_dm_text};
use agentsd::proposals::ProposalCards;
use async_trait::async_trait;
use chrono::{TimeZone, Utc};

const APP: &str = "app-console";
const GUILD: &str = "5000";
const OTHER_GUILD: &str = "6000";
const THREAD: &str = "7001";
const ADMIN: &str = "1001";

// ----- fakes -------------------------------------------------------------

/// Records calls as `"<bot> <op> <channel> …"`. Channels `7xxx` are in
/// [`GUILD`], `8xxx` in [`OTHER_GUILD`], `dm-*` are DM channels.
struct Discord {
    bot: &'static str,
    log: Arc<Mutex<Vec<String>>>,
}

impl Discord {
    fn push(&self, s: String) {
        self.log.lock().unwrap().push(format!("{} {s}", self.bot));
    }
}

#[async_trait]
impl DiscordApi for Discord {
    async fn placement(&self, _: &str) -> Result<ChannelPlacement, ChannelError> {
        Ok(ChannelPlacement::Main)
    }
    async fn create_thread_from_message(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<String, ChannelError> {
        unreachable!()
    }
    async fn create_thread(&self, _: &str, _: &str) -> Result<String, ChannelError> {
        unreachable!()
    }
    async fn send_message(&self, c: &str, text: &str) -> Result<(), ChannelError> {
        self.push(format!("send {c} {text}"));
        Ok(())
    }
    async fn reply(&self, c: &str, m: &str, _: &str) -> Result<(), ChannelError> {
        self.push(format!("reply {c} {m}"));
        Ok(())
    }
    async fn broadcast_typing(&self, _: &str) -> Result<(), ChannelError> {
        Ok(())
    }
    async fn open_dm(&self, user: &str) -> Result<String, ChannelError> {
        Ok(format!("dm-{user}"))
    }
    async fn send_card(&self, c: &str, _: &ProposalCard) -> Result<String, ChannelError> {
        self.push(format!("card {c}"));
        Ok("9001".into())
    }
    async fn edit_card(&self, c: &str, m: &str, _: &ProposalCard) -> Result<(), ChannelError> {
        self.push(format!("edit {c} {m}"));
        Ok(())
    }
    async fn channel_guild(&self, c: &str) -> Result<Option<String>, ChannelError> {
        Ok(match c.as_bytes().first() {
            Some(b'7') => Some(GUILD.into()),
            Some(b'8') => Some(OTHER_GUILD.into()),
            _ => None,
        })
    }
}

struct Handle(Arc<dyn DiscordApi>);

impl BotConnection for Handle {
    fn shutdown(&self) {}
    fn update_commands(&self, _: Vec<String>, _: Vec<String>) {}
    fn api(&self) -> Option<Arc<dyn DiscordApi>> {
        Some(self.0.clone())
    }
}

struct Connector {
    log: Arc<Mutex<Vec<String>>>,
}

impl BotConnector for Connector {
    fn connect(&self, _: BotSession) -> Box<dyn BotConnection> {
        Box::new(Handle(Arc::new(Discord {
            bot: "own",
            log: self.log.clone(),
        })))
    }
    fn connect_shared(&self, _: SharedSession) -> Option<Box<dyn BotConnection>> {
        Some(Box::new(Handle(Arc::new(Discord {
            bot: "shared",
            log: self.log.clone(),
        }))))
    }
}

/// Tenants in the map have their own bot.
struct Registry(HashMap<TenantId, ()>);

#[async_trait]
impl BotRegistry for Registry {
    async fn tenants_with_bot(&self) -> Result<Vec<TenantId>, BackendError> {
        Ok(self.0.keys().copied().collect())
    }
    async fn load(&self, tenant: TenantId) -> Result<Option<BotRecord>, BackendError> {
        Ok(self.0.get(&tenant).map(|()| BotRecord {
            tenant_status: TenantStatus::Active,
            bot_status: BotStatus::Active,
            token: SecretString::new("own-token"),
        }))
    }
    async fn allowed_guilds(&self, _: TenantId) -> Result<Vec<String>, BackendError> {
        Ok(Vec::new())
    }
    async fn set_status(&self, _: TenantId, _: BotStatus) -> Result<(), BackendError> {
        Ok(())
    }
}

struct Apps;

#[async_trait]
impl BotApplications for Apps {
    async fn current_application(&self, _: &SecretString) -> Result<CurrentApplication, RestError> {
        Ok(CurrentApplication {
            id: APP.into(),
            flags: 1 << 19,
        })
    }
}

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

// ----- world ----------------------------------------------------------------

struct World {
    _dir: tempfile::TempDir,
    store: Store,
    channels: Arc<BotChannels>,
    log: Arc<Mutex<Vec<String>>>,
    scheduler: Scheduler,
    directory: Arc<AgentDirectory>,
    /// `shared` mode, claimed [`GUILD`], named "Acme *Ops*".
    shared: AgentSpec,
    /// `own` mode.
    own: AgentSpec,
}

fn spec_in(tenant: TenantId) -> AgentSpec {
    let mut s = agent_spec("alpha");
    s.tenant_id = tenant;
    s.key = AgentKey::derive(tenant, &s.id);
    s
}

async fn world() -> World {
    let store = Store::open_in_memory().await.unwrap();
    let shared = spec_in(
        store
            .operator()
            .create_tenant("Acme *Ops*", "owner-a")
            .await
            .unwrap()
            .id,
    );
    let own = spec_in(
        store
            .operator()
            .create_tenant("Own", "owner-b")
            .await
            .unwrap()
            .id,
    );
    agents_store::testing::register_test_agents(&store, &[shared.clone(), own.clone()])
        .await
        .unwrap();
    store
        .tenant(shared.tenant_id)
        .claim_guild(GUILD, "Guild", ADMIN, 90, 20)
        .await
        .unwrap();
    store
        .tenant(shared.tenant_id)
        .bind_channel(FakeChannel::KIND, "7100", shared.key, ADMIN)
        .await
        .unwrap();
    let log = Arc::new(Mutex::new(Vec::new()));
    let (sup, _task) = BotSupervisor::spawn_with_shared(
        Arc::new(Registry(HashMap::from([(own.tenant_id, ())]))),
        Arc::new(Connector { log: log.clone() }),
        SupervisorOptions::default(),
        Some(SharedBot {
            token: SecretString::new("shared-token"),
            application_id: APP.into(),
            applications: Arc::new(Apps),
            claims: Arc::new(StoreSharedClaims::new(store.clone())),
            resolver: Arc::new(StoreResolver::new(store.operator())),
        }),
    );
    sup.flush().await;
    let channels = Arc::new(BotChannels::new(store.clone()));
    channels.attach(sup);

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
    let scheduler = Scheduler::new(SchedulerDeps {
        store: store.clone(),
        runner: Arc::new(NoRunner),
        channels: Arc::new(SharedChannels::new(vec![Arc::new(FakeChannel::default())])),
        agents: Arc::new(agents_scheduler::StaticAgents::new(vec![
            shared.clone(),
            own.clone(),
        ])),
        clock: Arc::new(ManualClock::new(
            Utc.with_ymd_and_hms(2026, 3, 2, 3, 0, 0).unwrap(),
        )),
        gate: Arc::new(agents_scheduler::AllowAll),
        settings: SchedulerSettings {
            tick_interval: StdDuration::from_secs(15),
            min_interval: StdDuration::from_secs(600),
            catch_up_window: StdDuration::from_secs(3600),
            run_timeout: StdDuration::from_secs(5),
        },
    });
    World {
        _dir: dir,
        store,
        channels,
        log,
        scheduler,
        directory,
        shared,
        own,
    }
}

impl World {
    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    async fn dm(&self, tenant: TenantId, user: &str, text: &str) -> Result<(), ChannelError> {
        let channel = self
            .channels
            .channel(tenant, agents_channel_discord::KIND)
            .expect("a channel");
        channel
            .send(
                OutboundTarget::DirectMessage {
                    channel_kind: agents_channel_discord::KIND.into(),
                    user_id: user.into(),
                },
                OutboundMessage { text: text.into() },
            )
            .await
            .map(|_| ())
    }
}

// ----- tests ----------------------------------------------------------------

#[tokio::test]
async fn shared_tenant_scheduled_dm_goes_through_the_shared_bot_with_the_workspace_name() {
    let w = world().await;
    w.dm(w.shared.tenant_id, "42", "Daily summary")
        .await
        .unwrap();
    w.dm(w.own.tenant_id, "43", "Own summary").await.unwrap();
    assert_eq!(
        w.log(),
        vec![
            "shared send dm-42 **Acme \\*Ops\\***\nDaily summary".to_owned(),
            "own send dm-43 Own summary".to_owned(),
        ]
    );
    assert_eq!(
        workspace_dm_text("Acme *Ops*", "Daily summary"),
        "**Acme \\*Ops\\***\nDaily summary"
    );
}

#[tokio::test]
async fn shared_tenant_cannot_post_outside_its_claimed_guilds() {
    let w = world().await;
    let channel = w
        .channels
        .channel(w.shared.tenant_id, agents_channel_discord::KIND)
        .unwrap();
    let to = |key: &str| {
        OutboundTarget::Conversation(ConversationRef {
            channel_kind: agents_channel_discord::KIND.into(),
            channel_key: key.into(),
            conversation_key: key.into(),
        })
    };
    channel
        .send(to("7100"), OutboundMessage { text: "ok".into() })
        .await
        .unwrap();
    // A channel in a guild the tenant has not claimed (e.g. a leftover
    // binding from its own-bot days) is refused.
    assert!(
        channel
            .send(
                to("8100"),
                OutboundMessage {
                    text: "leak".into()
                }
            )
            .await
            .is_err()
    );
    assert_eq!(w.log(), vec!["shared send 7100 ok".to_owned()]);
    let _ = &w.store;
}

#[tokio::test]
async fn shared_tenant_proposal_card_is_posted_and_updated_by_the_shared_bot() {
    let w = world().await;
    let cards = ProposalCards::new(w.scheduler.clone(), w.directory.clone(), w.channels.clone());
    let mut events = w.scheduler.proposal_events();
    let svc = w.scheduler.service(w.shared.tenant_id);
    let p = svc
        .propose(
            &AgentId::new("alpha").unwrap(),
            &Actor::Agent {
                run_id: "run-1".into(),
                requester: ADMIN.into(),
            },
            ScheduleChange::Create(ScheduleDraftInput {
                cron: "0 9 * * *".into(),
                timezone: "Asia/Taipei".into(),
                prompt: "Summarize".into(),
                delivery: ScheduleDelivery::channel(FakeChannel::KIND, "7100"),
            }),
            ProposalOrigin {
                guild_id: Some(GUILD.into()),
                channel_id: Some("7100".into()),
                thread_id: Some(THREAD.into()),
                channel_kind: None,
            },
        )
        .await
        .unwrap();
    cards.post(&p).await.unwrap();
    svc.approve(p.id, ADMIN, DecisionSource::Console)
        .await
        .unwrap();
    let ev = tokio::time::timeout(StdDuration::from_secs(5), events.recv())
        .await
        .unwrap()
        .unwrap();
    cards.on_event(&ev).await;
    assert_eq!(
        w.log(),
        vec![
            format!("shared card {THREAD}"),
            format!("shared edit {THREAD} 9001"),
            format!("shared reply {THREAD} 9001"),
        ]
    );
}
