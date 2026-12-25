//! Shared fakes for the acceptance tests (public API only).
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use agents_channel_discord::AccessLists;
use agents_channel_discord::{
    AccessPolicy, AgentDirectory, BackendError, Backends, Bindings, ChannelPlacement,
    CommandContext, CommandResult, DiscordApi, Invoker, ScheduleCommands, StaticAgentDirectory,
};
use agents_core::AgentId;
use agents_core::channel::{Author, ChannelError, InboundHandler, InboundMessage};
use agents_core::testing::agent_spec;
use async_trait::async_trait;

pub const GUILD: &str = "1000";
pub const ADMIN_USER: &str = "11";
pub const ADMIN_ROLE: &str = "77";

pub fn id(s: &str) -> AgentId {
    AgentId::new(s).unwrap()
}

pub fn policy() -> Arc<AccessPolicy> {
    Arc::new(AccessPolicy::new(&AccessLists {
        allowed_guilds: vec![GUILD.into(), "1001".into()],
        admin_user_ids: vec![ADMIN_USER.into()],
        admin_role_ids: vec![ADMIN_ROLE.into()],
    }))
}

pub fn invoker(user: &str, roles: &[&str]) -> Invoker {
    Invoker {
        guild_id: GUILD.into(),
        user_id: user.into(),
        role_ids: roles.iter().map(|r| r.to_string()).collect(),
    }
}

/// Agents `alpha` ("Alpha Bot"), `beta` (enabled) and `sleepy` (disabled).
pub fn directory() -> Arc<dyn AgentDirectory> {
    let mut sleepy = agent_spec("sleepy");
    sleepy.disabled = true;
    let mut alpha = agent_spec("alpha");
    alpha.name = "Alpha Bot".into();
    let specs = [alpha, agent_spec("beta"), sleepy];
    Arc::new(StaticAgentDirectory::from_specs(specs.iter()))
}

#[derive(Default)]
pub struct MemBindings {
    pub map: Mutex<HashMap<String, AgentId>>,
    pub writes: Mutex<Vec<String>>,
}

impl MemBindings {
    pub fn with(pairs: &[(&str, &str)]) -> Arc<Self> {
        let me = Self::default();
        for (c, a) in pairs {
            me.map.lock().unwrap().insert(c.to_string(), id(a));
        }
        Arc::new(me)
    }

    pub fn snapshot(&self) -> HashMap<String, AgentId> {
        self.map.lock().unwrap().clone()
    }

    pub fn writes(&self) -> Vec<String> {
        self.writes.lock().unwrap().clone()
    }
}

#[async_trait]
impl Bindings for MemBindings {
    async fn get(&self, channel_id: &str) -> Result<Option<AgentId>, BackendError> {
        Ok(self.map.lock().unwrap().get(channel_id).cloned())
    }
    async fn bind(
        &self,
        channel_id: &str,
        agent: &AgentId,
        by_user: &str,
    ) -> Result<Option<AgentId>, BackendError> {
        self.writes
            .lock()
            .unwrap()
            .push(format!("bind {channel_id} {agent} {by_user}"));
        Ok(self
            .map
            .lock()
            .unwrap()
            .insert(channel_id.to_owned(), agent.clone()))
    }
    async fn unbind(&self, channel_id: &str) -> Result<Option<AgentId>, BackendError> {
        self.writes
            .lock()
            .unwrap()
            .push(format!("unbind {channel_id}"));
        Ok(self.map.lock().unwrap().remove(channel_id))
    }
}

/// Records every backend call as `agent|channel|user|what`.
#[derive(Default)]
pub struct Recorder(pub Mutex<Vec<String>>);

impl Recorder {
    fn rec(&self, ctx: &CommandContext, what: &str) -> CommandResult {
        let line = format!("{}|{}|{}|{what}", ctx.agent, ctx.channel_id, ctx.user_id);
        self.0.lock().unwrap().push(line.clone());
        if what.contains("fail") {
            Err(format!("backend error: {what}"))
        } else {
            Ok(format!("ok: {line}"))
        }
    }

    pub fn calls(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

#[async_trait]
impl ScheduleCommands for Recorder {
    async fn add(
        &self,
        ctx: &CommandContext,
        cron: &str,
        timezone: Option<&str>,
        prompt: &str,
    ) -> CommandResult {
        self.rec(ctx, &format!("add {cron} {timezone:?} {prompt}"))
    }
    async fn list(&self, ctx: &CommandContext) -> CommandResult {
        self.rec(ctx, "list")
    }
    async fn pause(&self, ctx: &CommandContext, s: &str) -> CommandResult {
        self.rec(ctx, &format!("pause {s}"))
    }
    async fn resume(&self, ctx: &CommandContext, s: &str) -> CommandResult {
        self.rec(ctx, &format!("resume {s}"))
    }
    async fn delete(&self, ctx: &CommandContext, s: &str) -> CommandResult {
        self.rec(ctx, &format!("delete {s}"))
    }
    async fn run(&self, ctx: &CommandContext, s: &str) -> CommandResult {
        self.rec(ctx, &format!("run {s}"))
    }
}

pub struct World {
    pub bindings: Arc<MemBindings>,
    pub schedules: Arc<Recorder>,
}

impl World {
    pub fn new(bound: &[(&str, &str)]) -> Self {
        Self {
            bindings: MemBindings::with(bound),
            schedules: Arc::new(Recorder::default()),
        }
    }

    pub fn backends(&self) -> Backends {
        Backends {
            bindings: self.bindings.clone(),
            agents: directory(),
            schedules: self.schedules.clone(),
        }
    }
}

/// Fake Discord API. Threads created by the bot get ids `thread-<n>` and are
/// remembered as bot-created threads of their parent.
#[derive(Default)]
pub struct FakeApi {
    pub placements: Mutex<HashMap<String, ChannelPlacement>>,
    pub calls: Mutex<Vec<String>>,
    pub sent: Mutex<Vec<(String, String)>>,
    counter: Mutex<u64>,
}

impl FakeApi {
    pub fn thread(&self, thread: &str, parent: &str, by_bot: bool) {
        self.placements.lock().unwrap().insert(
            thread.into(),
            ChannelPlacement::Thread {
                parent_id: parent.into(),
                created_by_bot: by_bot,
            },
        );
    }

    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    pub fn sent(&self) -> Vec<(String, String)> {
        self.sent.lock().unwrap().clone()
    }

    fn log(&self, line: String) {
        self.calls.lock().unwrap().push(line);
    }

    fn next_thread(&self, parent: &str) -> String {
        let n = {
            let mut n = self.counter.lock().unwrap();
            *n += 1;
            *n
        };
        let tid = format!("thread-{n}");
        self.thread(&tid, parent, true);
        tid
    }
}

#[async_trait]
impl DiscordApi for FakeApi {
    async fn placement(&self, channel_id: &str) -> Result<ChannelPlacement, ChannelError> {
        Ok(self
            .placements
            .lock()
            .unwrap()
            .get(channel_id)
            .cloned()
            .unwrap_or(ChannelPlacement::Main))
    }
    async fn create_thread_from_message(
        &self,
        channel_id: &str,
        message_id: &str,
        name: &str,
    ) -> Result<String, ChannelError> {
        self.log(format!("thread_from {channel_id} {message_id} {name}"));
        Ok(self.next_thread(channel_id))
    }
    async fn create_thread(&self, channel_id: &str, name: &str) -> Result<String, ChannelError> {
        self.log(format!("thread {channel_id} {name}"));
        Ok(self.next_thread(channel_id))
    }
    async fn send_message(&self, channel_id: &str, content: &str) -> Result<(), ChannelError> {
        self.log(format!("send {channel_id}"));
        self.sent
            .lock()
            .unwrap()
            .push((channel_id.into(), content.into()));
        Ok(())
    }
    async fn reply(
        &self,
        channel_id: &str,
        message_id: &str,
        content: &str,
    ) -> Result<(), ChannelError> {
        self.log(format!("reply {channel_id} {message_id} {content}"));
        Ok(())
    }
    async fn broadcast_typing(&self, channel_id: &str) -> Result<(), ChannelError> {
        self.log(format!("typing {channel_id}"));
        Ok(())
    }
    async fn create_reaction(
        &self,
        channel_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> Result<(), ChannelError> {
        self.log(format!("react {channel_id} {message_id} {emoji}"));
        Ok(())
    }
    async fn delete_own_reaction(
        &self,
        channel_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> Result<(), ChannelError> {
        self.log(format!("unreact {channel_id} {message_id} {emoji}"));
        Ok(())
    }
    async fn send_message_id(
        &self,
        channel_id: &str,
        content: &str,
    ) -> Result<String, ChannelError> {
        self.log(format!("send_id {channel_id}"));
        self.sent
            .lock()
            .unwrap()
            .push((channel_id.into(), content.into()));
        let n = {
            let mut n = self.counter.lock().unwrap();
            *n += 1;
            *n
        };
        Ok(format!("msg-{n}"))
    }
    async fn edit_message(
        &self,
        channel_id: &str,
        message_id: &str,
        content: &str,
    ) -> Result<(), ChannelError> {
        self.log(format!("edit {channel_id} {message_id} {content}"));
        Ok(())
    }
    async fn delete_message(&self, channel_id: &str, message_id: &str) -> Result<(), ChannelError> {
        self.log(format!("delete {channel_id} {message_id}"));
        Ok(())
    }
}

#[derive(Default)]
pub struct Inbox(pub Mutex<Vec<InboundMessage>>);

#[async_trait]
impl InboundHandler for Inbox {
    async fn handle(&self, msg: InboundMessage) {
        self.0.lock().unwrap().push(msg);
    }
}

/// Router tests hand messages to the inbox directly.
impl agents_channel_discord::MessageHandoff for Inbox {
    fn hand_off(&self, msg: InboundMessage) {
        self.0.lock().unwrap().push(msg);
    }
}

impl Inbox {
    pub fn all(&self) -> Vec<InboundMessage> {
        self.0.lock().unwrap().clone()
    }
}

pub fn author(id: &str) -> Author {
    Author {
        id: id.into(),
        display_name: format!("user-{id}"),
    }
}
