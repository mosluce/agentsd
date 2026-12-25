//! Slash-command logic, independent of poise.
//!
//! Every management command is admin-only and scoped to the tenant whose bot
//! received it: the guild must be one of the tenant's allowed guilds, the
//! invoker must be one of the tenant's admins, and agents are resolved
//! through the tenant's own agent directory (an agent of another tenant is
//! reported exactly like an unknown one). Replies are plain strings that the
//! poise layer sends as ephemeral messages.

use std::sync::Arc;

use agents_core::AgentId;
use agents_core::channel::{Author, InboundHandler};

use crate::access::{Invoker, TenantAccess};
use crate::backend::{
    AgentDirectory, BackendError, Bindings, CommandContext, CommandResult, ScheduleCommands,
};

pub const NOT_ADMIN: &str = "Only bot admins can run this command.";
pub const NOT_BOUND: &str =
    "This channel is not bound to an agent. An admin can bind one with `/agent bind`.";
pub const GUILD_NOT_ALLOWED: &str = "This server isn't allowed for this bot. A workspace admin can allow it in the console (Servers page).";
const BACKEND_FAILED: &str = "Something went wrong; please try again later.";
/// Reply to `/new` from someone who is not an owner of the tenant.
pub const NOT_OWNER: &str = "Only an owner of this workspace can use this command.";
/// Reply to `/new` once the direct-message conversation was reset.
pub const NEW_CONVERSATION_STARTED: &str = "Started a new conversation.";
/// Reply to `/new` when the reset failed (nothing was changed).
pub const NEW_CONVERSATION_FAILED: &str =
    "Couldn't start a new conversation; please try again later.";

/// The platform-provided backends the adapter talks to.
#[derive(Clone)]
pub struct Backends {
    pub bindings: Arc<dyn Bindings>,
    pub agents: Arc<dyn AgentDirectory>,
    pub schedules: Arc<dyn ScheduleCommands>,
}

/// `/schedule` subcommands and their arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduleCommand {
    Add {
        cron: String,
        timezone: Option<String>,
        prompt: String,
    },
    List,
    Pause(String),
    Resume(String),
    Delete(String),
    Run(String),
}

#[derive(Clone)]
pub struct Commands {
    access: Arc<dyn TenantAccess>,
    backends: Backends,
}

impl Commands {
    pub fn new(access: Arc<dyn TenantAccess>, backends: Backends) -> Self {
        Self { access, backends }
    }

    /// Guild allow-list check, then admin check. The error is the reply.
    pub async fn authorize(&self, invoker: &Invoker) -> Result<(), String> {
        match self.access.check_guild(&invoker.guild_id).await {
            Ok(true) => {}
            Ok(false) => {
                tracing::warn!(
                    guild_id = %invoker.guild_id,
                    "refusing a command from a guild that is not allowed"
                );
                return Err(GUILD_NOT_ALLOWED.into());
            }
            Err(e) => return Err(backend_failed("guild check", &e)),
        }
        match self.access.check_admin(invoker).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(NOT_ADMIN.into()),
            Err(e) => Err(backend_failed("admin check", &e)),
        }
    }

    /// `/agent bind agent:<id>` run in text channel `channel_id`.
    pub async fn bind(&self, invoker: &Invoker, channel_id: &str, agent: &str) -> String {
        if let Err(reply) = self.authorize(invoker).await {
            return reply;
        }
        let Some(agent) = AgentId::new(agent.trim()).ok() else {
            return format!("Unknown agent `{}`.", agent.trim());
        };
        let Some(info) = self.backends.agents.lookup(&agent).await else {
            return format!("Unknown agent `{agent}`.");
        };
        match self
            .backends
            .bindings
            .bind(channel_id, &agent, &invoker.user_id)
            .await
        {
            Ok(Some(previous)) if previous == agent => {
                format!(
                    "This channel is already bound to `{agent}` ({}).",
                    info.name
                )
            }
            Ok(Some(previous)) => format!(
                "Rebound this channel from `{previous}` to `{agent}` ({}).",
                info.name
            ),
            Ok(None) => format!("Bound this channel to `{agent}` ({}).", info.name),
            Err(e) => backend_failed("bind", &e),
        }
    }

    /// `/agent unbind` run in text channel `channel_id`.
    pub async fn unbind(&self, invoker: &Invoker, channel_id: &str) -> String {
        if let Err(reply) = self.authorize(invoker).await {
            return reply;
        }
        match self.backends.bindings.unbind(channel_id).await {
            Ok(Some(previous)) => format!("Unbound this channel from `{previous}`."),
            Ok(None) => "This channel was not bound to an agent.".into(),
            Err(e) => backend_failed("unbind", &e),
        }
    }

    /// Admin check plus agent resolution from the channel binding, shared by
    /// all agent-scoped management commands. The error is the reply.
    pub async fn context(
        &self,
        invoker: &Invoker,
        channel_id: &str,
    ) -> Result<CommandContext, String> {
        self.authorize(invoker).await?;
        match self.backends.bindings.get(channel_id).await {
            Ok(Some(agent)) => Ok(CommandContext {
                agent,
                channel_id: channel_id.to_owned(),
                user_id: invoker.user_id.clone(),
            }),
            Ok(None) => Err(NOT_BOUND.into()),
            Err(e) => Err(backend_failed("binding lookup", &e)),
        }
    }

    pub async fn schedule(
        &self,
        invoker: &Invoker,
        channel_id: &str,
        cmd: ScheduleCommand,
    ) -> String {
        let ctx = match self.context(invoker, channel_id).await {
            Ok(ctx) => ctx,
            Err(reply) => return reply,
        };
        let s = &self.backends.schedules;
        let result = match &cmd {
            ScheduleCommand::Add {
                cron,
                timezone,
                prompt,
            } => s.add(&ctx, cron, timezone.as_deref(), prompt).await,
            ScheduleCommand::List => s.list(&ctx).await,
            ScheduleCommand::Pause(id) => s.pause(&ctx, id).await,
            ScheduleCommand::Resume(id) => s.resume(&ctx, id).await,
            ScheduleCommand::Delete(id) => s.delete(&ctx, id).await,
            ScheduleCommand::Run(id) => s.run(&ctx, id).await,
        };
        flatten(result)
    }

    /// Owner check of the direct-message command `/new` (no guild
    /// involved). The error is the reply; a failed check refuses.
    pub async fn authorize_owner(&self, user_id: &str) -> Result<(), String> {
        match self.access.check_owner(user_id).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(NOT_OWNER.into()),
            Err(e) => Err(backend_failed("owner check", &e)),
        }
    }
}

/// `/new` run by `owner` (already authorized with
/// [`Commands::authorize_owner`]) in the direct-message channel
/// `dm_channel_id`: asks the platform to start a new conversation in place of
/// that channel's conversation (see
/// [`crate::router::direct_conversation`]). Returns the reply.
pub async fn new_direct_conversation(
    handler: &dyn InboundHandler,
    owner: &Author,
    dm_channel_id: &str,
) -> String {
    let conversation = crate::router::direct_conversation(dm_channel_id);
    match handler.reset_direct_conversation(owner, conversation).await {
        Ok(()) => NEW_CONVERSATION_STARTED.into(),
        Err(e) => {
            tracing::error!(error = %e, "resetting a direct-message conversation failed");
            NEW_CONVERSATION_FAILED.into()
        }
    }
}

fn flatten(result: CommandResult) -> String {
    result.unwrap_or_else(|e| e)
}

fn backend_failed(what: &str, e: &BackendError) -> String {
    tracing::error!(error = %e, "{what} failed");
    BACKEND_FAILED.into()
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use agents_core::testing::agent_spec;
    use async_trait::async_trait;

    use super::*;
    use crate::access::{AccessLists, AccessPolicy};
    use crate::backend::StaticAgentDirectory;

    #[derive(Default)]
    pub(crate) struct MemBindings(pub Mutex<HashMap<String, AgentId>>);

    impl MemBindings {
        pub fn with(pairs: &[(&str, &str)]) -> Self {
            Self(Mutex::new(
                pairs
                    .iter()
                    .map(|(c, a)| (c.to_string(), AgentId::new(*a).unwrap()))
                    .collect(),
            ))
        }

        pub fn snapshot(&self) -> HashMap<String, AgentId> {
            self.0.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Bindings for MemBindings {
        async fn get(&self, channel_id: &str) -> Result<Option<AgentId>, BackendError> {
            Ok(self.0.lock().unwrap().get(channel_id).cloned())
        }
        async fn bind(
            &self,
            channel_id: &str,
            agent: &AgentId,
            _by_user: &str,
        ) -> Result<Option<AgentId>, BackendError> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .insert(channel_id.to_owned(), agent.clone()))
        }
        async fn unbind(&self, channel_id: &str) -> Result<Option<AgentId>, BackendError> {
            Ok(self.0.lock().unwrap().remove(channel_id))
        }
    }

    /// Records calls and echoes them back as the reply.
    #[derive(Default)]
    pub(crate) struct Recorder(pub Mutex<Vec<String>>);

    impl Recorder {
        fn record(&self, ctx: &CommandContext, what: String) -> CommandResult {
            let line = format!("{}@{}:{what}", ctx.agent, ctx.channel_id);
            self.0.lock().unwrap().push(line.clone());
            if what.contains("bad") {
                Err(format!("rejected {what}"))
            } else {
                Ok(line)
            }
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
            self.record(ctx, format!("add {cron} {timezone:?} {prompt}"))
        }
        async fn list(&self, ctx: &CommandContext) -> CommandResult {
            self.record(ctx, "list".into())
        }
        async fn pause(&self, ctx: &CommandContext, id: &str) -> CommandResult {
            self.record(ctx, format!("pause {id}"))
        }
        async fn resume(&self, ctx: &CommandContext, id: &str) -> CommandResult {
            self.record(ctx, format!("resume {id}"))
        }
        async fn delete(&self, ctx: &CommandContext, id: &str) -> CommandResult {
            self.record(ctx, format!("delete {id}"))
        }
        async fn run(&self, ctx: &CommandContext, id: &str) -> CommandResult {
            self.record(ctx, format!("run {id}"))
        }
    }

    pub(crate) fn policy() -> Arc<AccessPolicy> {
        Arc::new(AccessPolicy::new(&AccessLists {
            allowed_guilds: vec!["100".into()],
            admin_user_ids: vec!["1".into()],
            admin_role_ids: vec!["50".into()],
        }))
    }

    pub(crate) fn directory() -> Arc<StaticAgentDirectory> {
        let mut off = agent_spec("agent-off");
        off.disabled = true;
        Arc::new(StaticAgentDirectory::from_specs(&[
            agent_spec("agent-a"),
            agent_spec("agent-b"),
            off,
        ]))
    }

    struct Fixture {
        commands: Commands,
        bindings: Arc<MemBindings>,
        recorder: Arc<Recorder>,
    }

    fn fixture(bound: &[(&str, &str)]) -> Fixture {
        let bindings = Arc::new(MemBindings::with(bound));
        let recorder = Arc::new(Recorder::default());
        let backends = Backends {
            bindings: bindings.clone(),
            agents: directory(),
            schedules: recorder.clone(),
        };
        Fixture {
            commands: Commands::new(policy(), backends),
            bindings,
            recorder,
        }
    }

    fn user(id: &str, roles: &[&str]) -> Invoker {
        Invoker {
            guild_id: "100".into(),
            user_id: id.into(),
            role_ids: roles.iter().map(|r| r.to_string()).collect(),
        }
    }

    #[tokio::test]
    async fn admin_by_user_id_binds() {
        let f = fixture(&[]);
        let reply = f.commands.bind(&user("1", &[]), "c1", "agent-a").await;
        assert!(
            reply.contains("Bound") && reply.contains("agent-a"),
            "{reply}"
        );
        assert_eq!(f.bindings.snapshot()["c1"].as_str(), "agent-a");
    }

    #[tokio::test]
    async fn admin_by_role_binds() {
        let f = fixture(&[]);
        let reply = f
            .commands
            .bind(&user("9", &["3", "50"]), "c1", "agent-b")
            .await;
        assert!(reply.contains("Bound"), "{reply}");
        assert_eq!(f.bindings.snapshot()["c1"].as_str(), "agent-b");
    }

    #[tokio::test]
    async fn non_admin_is_refused_and_binding_unchanged() {
        let f = fixture(&[("c1", "agent-a")]);
        let before = f.bindings.snapshot();
        let outsider = user("9", &["3"]);
        assert_eq!(f.commands.bind(&outsider, "c1", "agent-b").await, NOT_ADMIN);
        assert_eq!(f.commands.unbind(&outsider, "c1").await, NOT_ADMIN);
        assert_eq!(f.commands.bind(&outsider, "c2", "agent-b").await, NOT_ADMIN);
        assert_eq!(f.bindings.snapshot(), before);
    }

    #[tokio::test]
    async fn rebind_reports_old_and_new_agent() {
        let f = fixture(&[("c1", "agent-a")]);
        let reply = f.commands.bind(&user("1", &[]), "c1", "agent-b").await;
        assert!(
            reply.contains("from `agent-a`") && reply.contains("to `agent-b`"),
            "{reply}"
        );
        assert_eq!(f.bindings.snapshot()["c1"].as_str(), "agent-b");
    }

    #[tokio::test]
    async fn unknown_agent_is_refused() {
        let f = fixture(&[("c1", "agent-a")]);
        for bad in ["agent-x", "Not An Id", "../etc"] {
            let reply = f.commands.bind(&user("1", &[]), "c1", bad).await;
            assert!(reply.starts_with("Unknown agent"), "{reply}");
        }
        assert_eq!(f.bindings.snapshot()["c1"].as_str(), "agent-a");
    }

    #[tokio::test]
    async fn unbind_reports_previous_agent() {
        let f = fixture(&[("c1", "agent-a")]);
        let reply = f.commands.unbind(&user("1", &[]), "c1").await;
        assert!(reply.contains("agent-a"), "{reply}");
        assert!(f.bindings.snapshot().is_empty());
        let reply = f.commands.unbind(&user("1", &[]), "c1").await;
        assert!(reply.contains("not bound"), "{reply}");
    }

    #[tokio::test]
    async fn schedule_resolves_agent_from_binding() {
        let f = fixture(&[("c1", "agent-a"), ("c2", "agent-b")]);
        let admin = user("1", &[]);
        let reply = f
            .commands
            .schedule(
                &admin,
                "c1",
                ScheduleCommand::Add {
                    cron: "0 9 * * 1-5".into(),
                    timezone: Some("Asia/Taipei".into()),
                    prompt: "summarize".into(),
                },
            )
            .await;
        assert_eq!(
            reply,
            "agent-a@c1:add 0 9 * * 1-5 Some(\"Asia/Taipei\") summarize"
        );
        let reply = f
            .commands
            .schedule(&admin, "c2", ScheduleCommand::List)
            .await;
        assert_eq!(reply, "agent-b@c2:list");
        // Backend errors are shown to the user as-is.
        let reply = f
            .commands
            .schedule(&admin, "c1", ScheduleCommand::Pause("bad".into()))
            .await;
        assert_eq!(reply, "rejected pause bad");
    }

    #[tokio::test]
    async fn schedule_requires_admin_and_binding() {
        let f = fixture(&[("c1", "agent-a")]);
        let reply = f
            .commands
            .schedule(&user("9", &[]), "c1", ScheduleCommand::List)
            .await;
        assert_eq!(reply, NOT_ADMIN);
        let reply = f
            .commands
            .schedule(&user("1", &[]), "c-unbound", ScheduleCommand::List)
            .await;
        assert_eq!(reply, NOT_BOUND);
        assert!(f.recorder.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn commands_from_a_disallowed_guild_say_so_and_change_nothing() {
        let f = fixture(&[("c1", "agent-a")]);
        let mut admin = user("1", &[]);
        admin.guild_id = "666".into();
        assert_eq!(
            f.commands.bind(&admin, "c1", "agent-b").await,
            GUILD_NOT_ALLOWED
        );
        assert_eq!(f.commands.unbind(&admin, "c1").await, GUILD_NOT_ALLOWED);
        assert_eq!(
            f.commands
                .schedule(&admin, "c1", ScheduleCommand::List)
                .await,
            GUILD_NOT_ALLOWED
        );
        assert_eq!(f.bindings.snapshot()["c1"].as_str(), "agent-a");
        assert!(f.recorder.0.lock().unwrap().is_empty());
    }

    /// Records `reset_direct_conversation` calls; fails when `fail` is set.
    #[derive(Default)]
    struct Resets {
        calls: Mutex<Vec<(Author, agents_core::channel::ConversationRef)>>,
        fail: bool,
    }

    #[async_trait]
    impl InboundHandler for Resets {
        async fn handle(&self, _: agents_core::channel::InboundMessage) {
            unreachable!("/new never dispatches a message")
        }
        async fn reset_direct_conversation(
            &self,
            owner: &Author,
            conversation: agents_core::channel::ConversationRef,
        ) -> Result<(), agents_core::channel::ChannelError> {
            self.calls
                .lock()
                .unwrap()
                .push((owner.clone(), conversation));
            if self.fail {
                return Err(agents_core::channel::ChannelError::Other("busy".into()));
            }
            Ok(())
        }
    }

    fn owner_commands() -> Commands {
        let access = (*policy()).clone().with_owners(["7"]);
        Commands::new(Arc::new(access), fixture(&[]).commands.backends)
    }

    #[tokio::test]
    async fn only_owners_may_start_a_new_direct_conversation() {
        let c = owner_commands();
        assert_eq!(c.authorize_owner("7").await, Ok(()));
        // An admin (by user id), a non-member.
        assert_eq!(c.authorize_owner("1").await, Err(NOT_OWNER.into()));
        assert_eq!(c.authorize_owner("9").await, Err(NOT_OWNER.into()));
    }

    #[tokio::test]
    async fn new_direct_conversation_resets_the_dm_conversation() {
        let handler = Resets::default();
        let owner = Author {
            id: "7".into(),
            display_name: "Olive".into(),
        };
        let reply = new_direct_conversation(&handler, &owner, "800").await;
        assert_eq!(reply, NEW_CONVERSATION_STARTED);
        let calls = handler.calls.lock().unwrap().clone();
        assert_eq!(
            calls,
            vec![(
                owner.clone(),
                agents_core::channel::ConversationRef {
                    channel_kind: "discord".into(),
                    channel_key: "800".into(),
                    conversation_key: "800".into(),
                }
            )]
        );

        let failing = Resets {
            fail: true,
            ..Resets::default()
        };
        let reply = new_direct_conversation(&failing, &owner, "800").await;
        assert_eq!(reply, NEW_CONVERSATION_FAILED);
    }

    #[tokio::test]
    async fn handlers_without_direct_messages_report_a_failure() {
        struct Plain;
        #[async_trait]
        impl InboundHandler for Plain {
            async fn handle(&self, _: agents_core::channel::InboundMessage) {}
        }
        let owner = Author {
            id: "7".into(),
            display_name: "Olive".into(),
        };
        assert_eq!(
            new_direct_conversation(&Plain, &owner, "800").await,
            NEW_CONVERSATION_FAILED
        );
    }
}
