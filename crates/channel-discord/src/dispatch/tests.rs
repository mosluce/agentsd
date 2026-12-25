//! [`DiscordDispatch`] driven by saved payloads, with fakes: per-tenant
//! services, a recording [`FakeApi`] per bot, recording interaction
//! replies and, for the webhook client, a local mock of Discord.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use agents_core::channel::{
    ChannelError, ConversationRef, InboundHandler, InboundMessage, InboundRoute,
};
use agents_core::{AgentId, TenantId};
use agents_store::ProposalKind;
use chrono::DateTime;
use tokio::sync::oneshot;

use super::*;
use crate::bot::TenantServices;
use crate::commands::tests::{MemBindings, Recorder, directory, policy};
use crate::commands::{
    Backends, GUILD_NOT_ALLOWED, NEW_CONVERSATION_STARTED, NOT_ADMIN, NOT_OWNER,
};
use crate::connection::GUILD_NOT_LINKED;
use crate::inbound::{PlacementV1, snowflake_ms};
use crate::mock_http::MockDiscord;
use crate::proposals::tests::{MemDecisions, proposal, view};
use crate::proposals::{ButtonAction, NO_PERMISSION, PROPOSAL_NOT_FOUND, custom_id};
use crate::resolver::{DmResolution, StaticResolver};
use crate::router::tests::FakeApi;

const GUILD: &str = "100";
const ADMIN: &str = "1";
const OWNER: &str = "7";
const DM: &str = "800";
/// A recent snowflake (2026): interaction and message ids.
const IX_ID: &str = "1440000000000000000";
const CONSOLE: &str = "https://agents.example.test";
const MAX_AGE: Duration = Duration::from_secs(840);

/// Records handed messages in the order runs start, and direct-message
/// resets (optionally held until released).
#[derive(Default)]
struct Inbox {
    msgs: Mutex<Vec<InboundMessage>>,
    resets: Mutex<Vec<ConversationRef>>,
    hold_reset: Mutex<Option<oneshot::Receiver<()>>>,
    /// Each run takes this long (the dispatch must not wait for it).
    run_ms: u64,
}

#[async_trait]
impl InboundHandler for Inbox {
    async fn handle(&self, msg: InboundMessage) {
        self.msgs.lock().unwrap().push(msg);
        if self.run_ms > 0 {
            tokio::time::sleep(Duration::from_millis(self.run_ms)).await;
        }
    }

    async fn reset_direct_conversation(
        &self,
        _owner: &Author,
        conversation: ConversationRef,
    ) -> Result<(), ChannelError> {
        let hold = self.hold_reset.lock().unwrap().take();
        if let Some(hold) = hold {
            let _ = hold.await;
        }
        self.resets.lock().unwrap().push(conversation);
        Ok(())
    }
}

impl Inbox {
    async fn taken(&self) -> Vec<InboundMessage> {
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        std::mem::take(&mut self.msgs.lock().unwrap())
    }
}

/// One tenant's fakes.
struct Tenant {
    id: TenantId,
    inbox: Arc<Inbox>,
    bindings: Arc<MemBindings>,
    schedules: Arc<Recorder>,
    decisions: Arc<MemDecisions>,
}

impl Tenant {
    fn new(inbox: Inbox) -> Self {
        Self {
            id: TenantId::random(),
            inbox: Arc::new(inbox),
            bindings: Arc::new(MemBindings::with(&[("c1", "agent-a")])),
            schedules: Arc::new(Recorder::default()),
            decisions: Arc::new(MemDecisions::default()),
        }
    }

    fn services(&self) -> TenantServices {
        let access = (*policy()).clone().with_owners([OWNER]);
        let agents = (*directory())
            .clone()
            .with_default_agent(AgentId::new("agent-a").unwrap());
        TenantServices {
            access: Arc::new(access),
            backends: Backends {
                bindings: self.bindings.clone(),
                agents: Arc::new(agents),
                schedules: self.schedules.clone(),
            },
            handler: self.inbox.clone(),
            proposals: self.decisions.clone(),
        }
    }
}

#[derive(Default)]
struct Factory(Mutex<HashMap<TenantId, TenantServices>>);

impl TenantServicesFactory for Factory {
    fn services(&self, tenant: TenantId) -> TenantServices {
        self.0
            .lock()
            .unwrap()
            .get(&tenant)
            .cloned()
            .expect("a known tenant")
    }
}

/// Bot clients: one fake per own tenant, one for the shared bot.
#[derive(Default)]
struct FakeApis {
    own: Mutex<HashMap<TenantId, Arc<FakeApi>>>,
    shared: Option<Arc<FakeApi>>,
}

#[async_trait]
impl ConnectionApis for FakeApis {
    async fn own_api(&self, tenant: TenantId) -> Option<Arc<dyn DiscordApi>> {
        let api = self.own.lock().unwrap().get(&tenant).cloned()?;
        Some(api)
    }
    fn shared_bot_api(&self) -> Option<Arc<dyn DiscordApi>> {
        let api = self.shared.clone()?;
        Some(api)
    }
}

/// Records every interaction answer; card edits fail while `fail_card`.
#[derive(Default)]
struct Replies {
    calls: Mutex<Vec<String>>,
    fail_card: AtomicBool,
}

impl Replies {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl InteractionReplies for Replies {
    async fn edit_original(&self, ix: &DiscordInteractionV1, content: &str) -> Result<(), String> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("edit {} {content}", ix.interaction_id));
        Ok(())
    }
    async fn edit_original_card(
        &self,
        ix: &DiscordInteractionV1,
        card: &ProposalCard,
    ) -> Result<(), String> {
        self.calls.lock().unwrap().push(format!(
            "card {} {} buttons={}",
            ix.interaction_id,
            card.title,
            card.buttons.len()
        ));
        if self.fail_card.load(Ordering::SeqCst) {
            Err("token expired".into())
        } else {
            Ok(())
        }
    }
    async fn follow_up(&self, ix: &DiscordInteractionV1, content: &str) -> Result<(), String> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("notice {} {content}", ix.interaction_id));
        Ok(())
    }
}

struct World {
    a: Tenant,
    b: Tenant,
    a_api: Arc<FakeApi>,
    shared_api: Arc<FakeApi>,
    resolver: Arc<StaticResolver>,
    replies: Arc<Replies>,
    dispatch: DiscordDispatch,
}

/// Tenant A is an `own` bot; tenant B is on the shared bot and claimed
/// [`GUILD`].
fn world_with(a_inbox: Inbox) -> World {
    let a = Tenant::new(a_inbox);
    let b = Tenant::new(Inbox::default());
    let factory = Arc::new(Factory::default());
    factory.0.lock().unwrap().insert(a.id, a.services());
    factory.0.lock().unwrap().insert(b.id, b.services());
    let a_api = Arc::new(FakeApi::default());
    let shared_api = Arc::new(FakeApi::default());
    let apis = FakeApis {
        own: Mutex::new(HashMap::from([(a.id, a_api.clone())])),
        shared: Some(shared_api.clone()),
    };
    let resolver = Arc::new(StaticResolver::new().with_guild(GUILD, b.id));
    let replies = Arc::new(Replies::default());
    let dispatch = DiscordDispatch::new(factory, Arc::new(apis), replies.clone(), MAX_AGE)
        .with_shared(resolver.clone(), CONSOLE);
    World {
        a,
        b,
        a_api,
        shared_api,
        resolver,
        replies,
        dispatch,
    }
}

fn world() -> World {
    world_with(Inbox::default())
}

fn own(t: &Tenant) -> String {
    agents_store::own_connection(t.id)
}

/// The queue row of `payload` as the consumer hands it over.
fn event(kind: &str, connection: &str, id: &str, payload: String) -> InboundEvent {
    InboundEvent {
        id: format!("discord:x:{id}"),
        kind: kind.into(),
        connection: connection.into(),
        chat_key: "discord:ch:c1".into(),
        event_ts_ms: snowflake_ms(id),
        received_at: DateTime::from_timestamp_millis(snowflake_ms(id)).unwrap(),
        payload_v: DISCORD_PAYLOAD_V,
        payload,
    }
}

fn message(guild: Option<&str>, channel: &str, author: &str, text: &str) -> DiscordMessageV1 {
    let mut msg = crate::router::tests::payload(guild, channel, guild.is_some(), text);
    msg.author_id = author.into();
    msg.placement = PlacementV1::Main;
    msg
}

fn message_event(connection: &str, msg: &DiscordMessageV1) -> InboundEvent {
    event(
        KIND_MESSAGE,
        connection,
        IX_ID,
        serde_json::to_string(msg).unwrap(),
    )
}

// ----- messages -------------------------------------------------------------

#[tokio::test]
async fn own_bot_message_routes_for_its_tenant_with_its_bot() {
    let w = world();
    let msg = message(Some(GUILD), "c1", "u1", "Summarize");
    let out = w.dispatch.dispatch(message_event(&own(&w.a), &msg)).await;
    assert_eq!(out, DispatchOutcome::Done);
    assert_eq!(
        *w.a_api.calls.lock().unwrap(),
        ["thread_from c1 m1 Summarize"]
    );
    assert!(w.shared_api.calls.lock().unwrap().is_empty());
    let msgs = w.a.inbox.taken().await;
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].conversation.conversation_key, "t-new");
    assert_eq!(msgs[0].text, "Summarize");
    assert!(w.b.inbox.taken().await.is_empty());
}

#[tokio::test]
async fn shared_bot_message_goes_to_the_guilds_claimant() {
    let w = world();
    let msg = message(Some(GUILD), "c1", "u1", "hello");
    let out = w.dispatch.dispatch(message_event("shared", &msg)).await;
    assert_eq!(out, DispatchOutcome::Done);
    assert_eq!(w.b.inbox.taken().await.len(), 1);
    assert!(w.a.inbox.taken().await.is_empty());
    assert_eq!(
        *w.shared_api.calls.lock().unwrap(),
        ["thread_from c1 m1 hello"]
    );

    // Not claimed (any more): ignored, no reply.
    w.resolver.set_guild(GUILD, None);
    let out = w.dispatch.dispatch(message_event("shared", &msg)).await;
    assert_eq!(out, DispatchOutcome::Done);
    assert!(w.b.inbox.taken().await.is_empty());
    assert_eq!(w.shared_api.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn unbound_mention_and_owner_dm_keep_their_outcomes() {
    let w = world();
    // Unbound channel: the "not bound" reply through the receiving bot.
    let msg = message(Some(GUILD), "c2", "u1", "hi");
    w.dispatch.dispatch(message_event(&own(&w.a), &msg)).await;
    let calls = w.a_api.calls.lock().unwrap().clone();
    assert_eq!(
        calls,
        [format!("reply c2 m1 {}", crate::router::NOT_BOUND_REPLY)]
    );

    // An owner's direct message: the default agent, no thread.
    let msg = message(None, DM, OWNER, "remember Falcon");
    w.dispatch.dispatch(message_event(&own(&w.a), &msg)).await;
    let msgs = w.a.inbox.taken().await;
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].route, InboundRoute::OwnerDirect);
    assert_eq!(msgs[0].conversation.conversation_key, DM);

    // Someone else's direct message: ignored silently.
    let msg = message(None, DM, "9", "hi");
    w.dispatch.dispatch(message_event(&own(&w.a), &msg)).await;
    assert!(w.a.inbox.taken().await.is_empty());
    assert_eq!(w.a_api.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn ambiguous_shared_dm_gets_the_console_link() {
    let w = world();
    w.resolver.set_dm(OWNER, DmResolution::Ambiguous);
    let msg = message(None, DM, OWNER, "hi");
    w.dispatch.dispatch(message_event("shared", &msg)).await;
    let calls = w.shared_api.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(
        calls[0].contains(&format!("{CONSOLE}/console")),
        "{calls:?}"
    );
}

/// The dispatch returns once the run is handed off; runs start in the
/// order of the events.
#[tokio::test]
async fn runs_are_spawned_in_event_order_without_waiting() {
    let w = world_with(Inbox {
        run_ms: 300,
        ..Default::default()
    });
    let started = std::time::Instant::now();
    for text in ["one", "two", "three"] {
        let mut msg = message(Some(GUILD), "t9", "u1", text);
        msg.mentions_bot = false;
        msg.placement = PlacementV1::Thread {
            parent_id: "c1".into(),
            created_by_bot: true,
        };
        let out = w.dispatch.dispatch(message_event(&own(&w.a), &msg)).await;
        assert_eq!(out, DispatchOutcome::Done);
    }
    assert!(started.elapsed() < Duration::from_millis(300));
    let texts: Vec<String> =
        w.a.inbox
            .taken()
            .await
            .into_iter()
            .map(|m| m.text)
            .collect();
    assert_eq!(texts, ["one", "two", "three"]);
}

#[tokio::test]
async fn unusable_events_are_skipped() {
    let w = world();
    let msg = message(Some(GUILD), "c1", "u1", "hi");
    let mut ev = message_event(&own(&w.a), &msg);
    ev.payload_v = DISCORD_PAYLOAD_V + 1;
    assert_eq!(
        w.dispatch.dispatch(ev).await,
        DispatchOutcome::Skipped("unknown_payload_version")
    );
    let mut ev = message_event(&own(&w.a), &msg);
    ev.payload = "{not json".into();
    assert_eq!(
        w.dispatch.dispatch(ev).await,
        DispatchOutcome::Skipped("bad_payload")
    );
    let ev = message_event("own:not-a-tenant", &msg);
    assert_eq!(
        w.dispatch.dispatch(ev).await,
        DispatchOutcome::Skipped("unknown_connection")
    );
    let mut ev = message_event(&own(&w.a), &msg);
    ev.kind = "reaction".into();
    assert_eq!(
        w.dispatch.dispatch(ev).await,
        DispatchOutcome::Skipped("unknown_kind")
    );
    // Tenant B has no own bot client.
    let ev = message_event(&own(&w.b), &msg);
    assert_eq!(
        w.dispatch.dispatch(ev).await,
        DispatchOutcome::Skipped("bot_unavailable")
    );
    assert!(w.a.inbox.taken().await.is_empty() && w.b.inbox.taken().await.is_empty());
}

// ----- slash commands -------------------------------------------------------

fn command(
    guild: Option<&str>,
    channel: &str,
    user: &str,
    name: &str,
    options: &[(&str, &str)],
) -> DiscordInteractionV1 {
    DiscordInteractionV1 {
        interaction_id: IX_ID.into(),
        token: "tok".into(),
        application_id: "99".into(),
        guild_id: guild.map(str::to_owned),
        channel_id: channel.into(),
        thread_parent_id: None,
        user_id: user.into(),
        user_display_name: format!("user-{user}"),
        role_ids: vec![],
        data: InteractionDataV1::Command {
            name: name.into(),
            options: options
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<BTreeMap<_, _>>(),
        },
    }
}

fn ix_event(connection: &str, ix: &DiscordInteractionV1) -> InboundEvent {
    let kind = match ix.data {
        InteractionDataV1::Command { .. } => KIND_COMMAND,
        InteractionDataV1::Component { .. } => KIND_COMPONENT,
    };
    let mut ev = event(
        kind,
        connection,
        &ix.interaction_id,
        serde_json::to_string(ix).unwrap(),
    );
    // Received just now.
    ev.event_ts_ms = Utc::now().timestamp_millis();
    ev
}

/// Runs `ix` on `connection` and returns the one command answer.
async fn answer(w: &World, connection: &str, ix: &DiscordInteractionV1) -> String {
    let before = w.replies.calls().len();
    let out = w.dispatch.dispatch(ix_event(connection, ix)).await;
    assert_eq!(out, DispatchOutcome::Done);
    let calls = w.replies.calls();
    assert_eq!(calls.len(), before + 1, "{calls:?}");
    calls[before]
        .strip_prefix(&format!("edit {IX_ID} "))
        .unwrap_or_else(|| panic!("not a command answer: {}", calls[before]))
        .to_owned()
}

#[tokio::test]
async fn bind_requires_an_admin_and_binds_for_the_tenant() {
    let w = world();
    let conn = own(&w.a);
    let text = answer(
        &w,
        &conn,
        &command(
            Some(GUILD),
            "c9",
            "5",
            "agent bind",
            &[("agent", "agent-b")],
        ),
    )
    .await;
    assert_eq!(text, NOT_ADMIN);
    assert!(!w.a.bindings.snapshot().contains_key("c9"));

    let text = answer(
        &w,
        &conn,
        &command(
            Some(GUILD),
            "c9",
            ADMIN,
            "agent bind",
            &[("agent", "agent-b")],
        ),
    )
    .await;
    assert!(
        text.starts_with("Bound this channel to `agent-b`"),
        "{text}"
    );
    assert_eq!(
        w.a.bindings.snapshot().get("c9"),
        Some(&AgentId::new("agent-b").unwrap())
    );

    // In a thread: told to use the channel (after the admin check).
    let mut ix = command(
        Some(GUILD),
        "t5",
        ADMIN,
        "agent bind",
        &[("agent", "agent-a")],
    );
    ix.thread_parent_id = Some("c9".into());
    assert_eq!(answer(&w, &conn, &ix).await, BIND_IN_THREAD);
    let mut ix = command(Some(GUILD), "t5", "5", "agent unbind", &[]);
    ix.thread_parent_id = Some("c9".into());
    assert_eq!(answer(&w, &conn, &ix).await, NOT_ADMIN);
    let mut ix = command(Some(GUILD), "t5", ADMIN, "agent unbind", &[]);
    ix.thread_parent_id = Some("c9".into());
    assert_eq!(answer(&w, &conn, &ix).await, UNBIND_IN_THREAD);

    let text = answer(
        &w,
        &conn,
        &command(Some(GUILD), "c9", ADMIN, "agent unbind", &[]),
    )
    .await;
    assert_eq!(text, "Unbound this channel from `agent-b`.");
    assert!(!w.a.bindings.snapshot().contains_key("c9"));

    // A guild the tenant does not allow.
    let text = answer(
        &w,
        &conn,
        &command(Some("666"), "c9", ADMIN, "agent unbind", &[]),
    )
    .await;
    assert_eq!(text, GUILD_NOT_ALLOWED);
}

#[tokio::test]
async fn schedule_commands_use_the_bound_agent_of_the_channel() {
    let w = world();
    let conn = own(&w.a);
    let text = answer(
        &w,
        &conn,
        &command(Some(GUILD), "c1", ADMIN, "schedule list", &[]),
    )
    .await;
    assert_eq!(text, "agent-a@c1:list");
    // From a thread: the parent channel's agent.
    let mut ix = command(Some(GUILD), "t1", ADMIN, "schedule run", &[("id", "s1")]);
    ix.thread_parent_id = Some("c1".into());
    assert_eq!(answer(&w, &conn, &ix).await, "agent-a@c1:run s1");
    let text = answer(
        &w,
        &conn,
        &command(
            Some(GUILD),
            "c1",
            ADMIN,
            "schedule add",
            &[
                ("cron", "0 9 * * *"),
                ("prompt", "news"),
                ("tz", "Asia/Taipei"),
            ],
        ),
    )
    .await;
    assert_eq!(text, "agent-a@c1:add 0 9 * * * Some(\"Asia/Taipei\") news");
    for (name, what) in [
        ("schedule pause", "pause s2"),
        ("schedule resume", "resume s2"),
        ("schedule delete", "delete s2"),
    ] {
        let text = answer(
            &w,
            &conn,
            &command(Some(GUILD), "c1", ADMIN, name, &[("id", "s2")]),
        )
        .await;
        assert_eq!(text, format!("agent-a@c1:{what}"));
    }
    // Not an admin: nothing runs.
    let before = w.a.schedules.0.lock().unwrap().len();
    let text = answer(
        &w,
        &conn,
        &command(Some(GUILD), "c1", "5", "schedule run", &[("id", "s1")]),
    )
    .await;
    assert_eq!(text, NOT_ADMIN);
    assert_eq!(w.a.schedules.0.lock().unwrap().len(), before);
}

#[tokio::test(flavor = "current_thread")]
async fn shared_bot_commands_resolve_the_guilds_tenant() {
    agents_core::testing::ensure_log_capture();
    let _logs =
        tracing::subscriber::set_default(crate::router::tests::log_capture::Capture::default());
    let w = world();
    let text = answer(
        &w,
        "shared",
        &command(Some(GUILD), "c1", ADMIN, "schedule list", &[]),
    )
    .await;
    assert_eq!(text, "agent-a@c1:list");
    assert_eq!(w.b.schedules.0.lock().unwrap().len(), 1);
    assert!(w.a.schedules.0.lock().unwrap().is_empty());

    let text = answer(
        &w,
        "shared",
        &command(Some("666"), "c1", ADMIN, "schedule list", &[]),
    )
    .await;
    assert_eq!(text, GUILD_NOT_LINKED);
}

#[tokio::test]
async fn new_is_dm_only_and_owner_only() {
    let w = world();
    let conn = own(&w.a);
    let text = answer(&w, &conn, &command(Some(GUILD), "c1", OWNER, "new", &[])).await;
    assert_eq!(text, NEW_ONLY_IN_DMS);
    let text = answer(&w, &conn, &command(None, DM, ADMIN, "new", &[])).await;
    assert_eq!(text, NOT_OWNER);
    assert!(w.a.inbox.resets.lock().unwrap().is_empty());
    let text = answer(&w, &conn, &command(None, DM, OWNER, "new", &[])).await;
    assert_eq!(text, NEW_CONVERSATION_STARTED);
    assert_eq!(
        w.a.inbox.resets.lock().unwrap()[0],
        crate::router::direct_conversation(DM)
    );
    let text = answer(&w, &conn, &command(None, DM, OWNER, "agent zap", &[])).await;
    assert_eq!(text, UNKNOWN_COMMAND);
}

/// `/new` is part of the ordered dispatch: it returns only after the
/// conversation reset (which waits for a run in progress).
#[tokio::test]
async fn new_waits_for_the_reset() {
    let (release, hold) = oneshot::channel();
    let inbox = Inbox::default();
    *inbox.hold_reset.lock().unwrap() = Some(hold);
    let w = Arc::new(world_with(inbox));
    let conn = own(&w.a);
    let task = {
        let w = w.clone();
        tokio::spawn(async move {
            w.dispatch
                .dispatch(ix_event(&conn, &command(None, DM, OWNER, "new", &[])))
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!task.is_finished());
    assert!(w.replies.calls().is_empty());
    release.send(()).unwrap();
    assert_eq!(task.await.unwrap(), DispatchOutcome::Done);
    assert_eq!(
        w.replies.calls(),
        [format!("edit {IX_ID} {NEW_CONVERSATION_STARTED}")]
    );
}

#[tokio::test]
async fn interactions_past_their_max_age_are_skipped() {
    let w = world();
    let ix = command(None, DM, OWNER, "new", &[]);
    let mut ev = ix_event(&own(&w.a), &ix);
    ev.event_ts_ms = Utc::now().timestamp_millis() - 841_000;
    assert_eq!(
        w.dispatch.dispatch(ev).await,
        DispatchOutcome::Skipped("interaction_expired")
    );
    assert!(w.replies.calls().is_empty());
    assert!(w.a.inbox.resets.lock().unwrap().is_empty());
}

// ----- proposal buttons -----------------------------------------------------

fn press(
    p: &agents_store::ScheduleProposal,
    user: &str,
    action: ButtonAction,
) -> DiscordInteractionV1 {
    DiscordInteractionV1 {
        interaction_id: IX_ID.into(),
        token: "tok".into(),
        application_id: "99".into(),
        guild_id: Some(GUILD.into()),
        channel_id: "900".into(),
        thread_parent_id: Some("200".into()),
        user_id: user.into(),
        user_display_name: format!("user-{user}"),
        role_ids: vec![],
        data: InteractionDataV1::Component {
            message_id: "555".into(),
            custom_id: custom_id(&p.id.to_string(), action),
        },
    }
}

/// Tenant A (own bot) with one pending proposal.
fn world_with_proposal() -> (World, agents_store::ScheduleProposal) {
    let v = view(proposal(ProposalKind::Create));
    let p = v.proposal.clone();
    let mut w = world();
    w.a.decisions = MemDecisions::with(v);
    // Rebuild the dispatch with tenant A's new decisions.
    let factory = Arc::new(Factory::default());
    factory.0.lock().unwrap().insert(w.a.id, w.a.services());
    factory.0.lock().unwrap().insert(w.b.id, w.b.services());
    let apis = FakeApis {
        own: Mutex::new(HashMap::from([(w.a.id, w.a_api.clone())])),
        shared: Some(w.shared_api.clone()),
    };
    w.dispatch = DiscordDispatch::new(factory, Arc::new(apis), w.replies.clone(), MAX_AGE)
        .with_shared(w.resolver.clone(), CONSOLE);
    (w, p)
}

#[tokio::test]
async fn admin_approval_updates_the_card_and_replies_in_the_thread() {
    let (w, p) = world_with_proposal();
    let out = w
        .dispatch
        .dispatch(ix_event(
            &own(&w.a),
            &press(&p, ADMIN, ButtonAction::Approve),
        ))
        .await;
    assert_eq!(out, DispatchOutcome::Done);
    let calls = w.replies.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(
        calls[0].starts_with(&format!("card {IX_ID} Schedule proposal"))
            && calls[0].ends_with("buttons=0"),
        "{calls:?}"
    );
    let bot = w.a_api.calls.lock().unwrap().clone();
    assert_eq!(bot.len(), 1, "{bot:?}");
    assert!(
        bot[0].starts_with("reply 900 555 This schedule proposal was approved by <@1>"),
        "{bot:?}"
    );
    assert_eq!(
        *w.a.decisions.decisions.lock().unwrap(),
        [format!("approve {} {ADMIN}", p.id)]
    );
}

#[tokio::test]
async fn a_failed_card_update_falls_back_to_the_bot() {
    let (w, p) = world_with_proposal();
    w.replies.fail_card.store(true, Ordering::SeqCst);
    w.dispatch
        .dispatch(ix_event(
            &own(&w.a),
            &press(&p, ADMIN, ButtonAction::Reject),
        ))
        .await;
    let bot = w.a_api.calls.lock().unwrap().clone();
    assert_eq!(bot.len(), 2, "{bot:?}");
    assert_eq!(bot[0], "edit_card 900 555");
    assert!(
        bot[1].starts_with("reply 900 555 This schedule proposal was rejected"),
        "{bot:?}"
    );
}

#[tokio::test]
async fn non_admin_gets_a_notice_and_nothing_changes() {
    let (w, p) = world_with_proposal();
    w.dispatch
        .dispatch(ix_event(&own(&w.a), &press(&p, "5", ButtonAction::Approve)))
        .await;
    assert_eq!(
        w.replies.calls(),
        [format!("notice {IX_ID} {NO_PERMISSION}")]
    );
    assert!(w.a.decisions.decisions.lock().unwrap().is_empty());
    assert!(w.a_api.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn already_decided_proposal_gets_a_notice_and_the_final_card() {
    let (w, p) = world_with_proposal();
    let ev = || ix_event(&own(&w.a), &press(&p, ADMIN, ButtonAction::Approve));
    w.dispatch.dispatch(ev()).await;
    w.a_api.calls.lock().unwrap().clear();
    w.dispatch.dispatch(ev()).await;
    let calls = w.replies.calls();
    assert_eq!(
        calls.last().unwrap(),
        &format!("notice {IX_ID} This proposal was already approved by <@1>.")
    );
    assert_eq!(*w.a_api.calls.lock().unwrap(), ["edit_card 900 555"]);
}

/// discord-shared-bot「跨租戶的按鈕」: on the shared bot, a proposal of
/// another tenant is reported as not found and nothing changes.
#[tokio::test(flavor = "current_thread")]
async fn shared_bot_button_for_another_tenants_proposal_is_not_found() {
    agents_core::testing::ensure_log_capture();
    let _logs =
        tracing::subscriber::set_default(crate::router::tests::log_capture::Capture::default());
    let (w, p) = world_with_proposal();
    // The proposal is tenant A's; the guild is B's.
    let resolver = StaticResolver::new()
        .with_guild(GUILD, w.b.id)
        .with_proposal(&p.id.to_string(), w.a.id);
    let factory = Arc::new(Factory::default());
    factory.0.lock().unwrap().insert(w.a.id, w.a.services());
    factory.0.lock().unwrap().insert(w.b.id, w.b.services());
    let dispatch = DiscordDispatch::new(
        factory,
        Arc::new(FakeApis {
            shared: Some(w.shared_api.clone()),
            ..Default::default()
        }),
        w.replies.clone(),
        MAX_AGE,
    )
    .with_shared(Arc::new(resolver), CONSOLE);
    dispatch
        .dispatch(ix_event("shared", &press(&p, ADMIN, ButtonAction::Approve)))
        .await;
    assert_eq!(
        w.replies.calls(),
        [format!("notice {IX_ID} {PROPOSAL_NOT_FOUND}")]
    );
    assert!(w.a.decisions.decisions.lock().unwrap().is_empty());
    assert!(w.shared_api.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn other_components_are_ignored() {
    let (w, p) = world_with_proposal();
    let mut ix = press(&p, ADMIN, ButtonAction::Approve);
    ix.data = InteractionDataV1::Component {
        message_id: "555".into(),
        custom_id: "something-else".into(),
    };
    let out = w.dispatch.dispatch(ix_event(&own(&w.a), &ix)).await;
    assert_eq!(out, DispatchOutcome::Done);
    assert!(w.replies.calls().is_empty());
    assert!(w.a_api.calls.lock().unwrap().is_empty());
}

// ----- the interaction webhook ----------------------------------------------

#[tokio::test]
async fn webhook_replies_use_the_interaction_token() {
    let mock = MockDiscord::start().await;
    let replies = WebhookReplies::new().with_api_base(format!("{}/api/v10", mock.base));
    let ix = command(Some(GUILD), "c1", ADMIN, "schedule list", &[]);
    replies.edit_original(&ix, "done <@1>").await.unwrap();
    replies.follow_up(&ix, "nope").await.unwrap();
    let card = crate::proposals::render_card(&view(proposal(ProposalKind::Create)));
    replies.edit_original_card(&ix, &card).await.unwrap();

    let r = mock.requests();
    assert_eq!(r.len(), 3, "{r:?}");
    assert_eq!(
        (r[0].method.as_str(), r[0].path.as_str()),
        ("PATCH", "/api/v10/webhooks/99/tok/messages/@original")
    );
    let body: serde_json::Value = serde_json::from_str(&r[0].body).unwrap();
    assert_eq!(body["content"], "done <@1>");
    assert_eq!(body["allowed_mentions"]["parse"], serde_json::json!([]));
    // No bot token: the interaction token authorizes it.
    assert!(r.iter().all(|r| r.auth.is_none()), "{r:?}");

    assert_eq!(
        (r[1].method.as_str(), r[1].path.as_str()),
        ("POST", "/api/v10/webhooks/99/tok")
    );
    let body: serde_json::Value = serde_json::from_str(&r[1].body).unwrap();
    assert_eq!(body["flags"], 64);
    assert_eq!(body["content"], "nope");

    assert_eq!(r[2].method, "PATCH");
    let body: serde_json::Value = serde_json::from_str(&r[2].body).unwrap();
    assert_eq!(body["embeds"][0]["title"], card.title);
    assert_eq!(
        body["components"][0]["components"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn webhook_reply_failures_never_carry_the_token() {
    let mock = MockDiscord::start().await;
    mock.fail("/api/v10/webhooks", 404);
    let replies = WebhookReplies::new().with_api_base(format!("{}/api/v10", mock.base));
    let mut ix = command(None, DM, OWNER, "new", &[]);
    ix.token = "secret-token".into();
    let err = replies.edit_original(&ix, "x").await.unwrap_err();
    assert!(!err.contains("secret-token"), "{err}");

    // Unreachable Discord.
    let replies = WebhookReplies::new().with_api_base("http://127.0.0.1:1");
    let err = replies.follow_up(&ix, "x").await.unwrap_err();
    assert!(!err.contains("secret-token"), "{err}");

    // A token that is not a plain path segment is never sent.
    let before = mock.requests().len();
    let replies = WebhookReplies::new().with_api_base(format!("{}/api/v10", mock.base));
    ix.token = "../../users/@me".into();
    assert!(replies.edit_original(&ix, "x").await.is_err());
    assert_eq!(mock.requests().len(), before);
}

#[test]
fn connections_parse() {
    let t = TenantId::random();
    assert_eq!(
        parse_connection(&agents_store::own_connection(t)),
        Some(Connection::Own(t))
    );
    assert_eq!(parse_connection("shared"), Some(Connection::Shared));
    assert_eq!(parse_connection("line"), None);
    assert_eq!(parse_connection("own:x"), None);
}
