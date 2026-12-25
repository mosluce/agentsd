//! Discord channel adapter.
//!
//! The crate is layered so that every decision can be tested without a
//! Discord gateway:
//!
//! - [`access`]: tenant guild allow-list and admin checks
//!   ([`TenantAccess`]).
//! - [`backend`]: traits the platform implements (bindings, agent directory,
//!   schedule command backend).
//! - [`store_backends`]: tenant-scoped access, agent and binding lookups on
//!   the store.
//! - [`commands`]: slash-command logic (guild and admin checks, agent
//!   resolution, replies), independent of poise.
//! - [`ingress`]: gateway messages and interactions normalized and saved in
//!   the inbound queue ([`InboundQueue`]), independent of serenity.
//! - [`router`]: turns an inbound Discord message into a dispatch decision and
//!   performs it through the small [`api::DiscordApi`] trait.
//! - [`supervisor`]: [`BotSupervisor`], one gateway connection per tenant
//!   plus the platform shared bot's, with the Discord client behind
//!   [`BotConnector`]; [`shared_api`] confines a `shared` mode tenant's
//!   outbound messages to its own guilds.
//! - [`apis`]: [`DiscordApis`], the worker's REST clients per tenant
//!   without any gateway connection (inbound-ingress-split D9).
//! - [`dispatch`]: [`DiscordDispatch`], the worker's handling of saved
//!   messages and interactions (routing, commands, proposal buttons).
//! - [`rest`]: bot-token REST calls outside the gateway ([`DiscordRest`]:
//!   token checks, the shared bot's guild list, leaving a guild).
//! - [`resolver`] and [`connection`]: the platform shared bot's per-event
//!   tenant resolution ([`TenantResolver`]) and the connection state
//!   ([`ConnectionState`]: one tenant's own bot, or the shared bot handing
//!   each event to the resolved tenant's [`TenantState`]).
//! - [`proposals`]: schedule proposal cards, their Approve / Reject buttons
//!   (admin-only) and decision updates in the proposal's thread.
//! - [`registration`]: validating and storing a tenant's bot token
//!   ([`BotRegistrar`]).
//! - [`tables`]: Markdown tables rewritten as aligned code blocks, since
//!   Discord does not render them.
//! - [`split`], [`typing`], [`attachments`]: reply splitting, typing
//!   indicator and attachment download helpers.
//! - [`adapter`] and the private `bot` module: the thin serenity / poise glue
//!   ([`SerenityConnector`], one connection per tenant, and
//!   [`TenantDiscordChannel`], outbound messages through a tenant's bot).

pub mod access;
pub mod adapter;
pub mod api;
pub mod apis;
pub mod attachments;
pub mod backend;
mod bot;
pub mod commands;
pub mod connection;
pub mod dispatch;
pub mod inbound;
pub mod ingress;
#[cfg(test)]
mod mock_http;
pub mod proposals;
pub mod registration;
pub mod resolver;
pub mod rest;
pub mod router;
pub mod shared_api;
pub mod split;
pub mod store_backends;
pub mod supervisor;
pub mod tables;
pub mod typing;

pub use access::{AccessLists, AccessPolicy, Invoker, TenantAccess};
pub use adapter::{TenantDiscordChannel, deliver};
pub use api::{ChannelPlacement, DiscordApi};
pub use apis::{ConnectionApis, DiscordApis, SharedRestBot};
pub use backend::{
    AgentDirectory, AgentInfo, BackendError, Bindings, CommandContext, CommandResult,
    ScheduleCommands, StaticAgentDirectory,
};
pub use bot::{SerenityConnector, TenantServices, TenantServicesFactory};
pub use commands::{Backends, Commands, ScheduleCommand};
pub use connection::{
    ConnectionState, DmTarget, GUILD_NOT_LINKED, SharedConnection, TenantState, TenantStateCache,
    dm_workspace_reply,
};
pub use dispatch::{DiscordDispatch, InteractionReplies, WebhookReplies};
pub use ingress::{InboundQueue, InboundSink};
pub use proposals::{
    ButtonAction, ButtonPress, ButtonResponse, Decided, DecidedVia, NoProposals, ProposalButtons,
    ProposalCard, ProposalDecisions, ProposalView,
};
pub use registration::{BotRegistrar, RegisterError, RegisteredBot};
pub use resolver::{DmResolution, StaticResolver, StoreResolver, TenantResolver};
pub use rest::{
    BotApplications, CurrentApplication, CurrentUser, DiscordRest, PartialGuild, RestError,
};
pub use router::{
    IgnoreReason, MessageEvent, MessageHandoff, MessageRouter, RouteOutcome, SpawnHandoff,
};
pub use shared_api::{ChannelGuilds, SharedTenantApi};
pub use split::{DISCORD_MESSAGE_LIMIT, split_message};
pub use store_backends::{StoreAccess, StoreAgents, StoreBindings};
pub use supervisor::{
    BotConnection, BotConnectionState, BotConnector, BotGuild, BotRecord, BotRegistry, BotSession,
    BotStatusView, BotSupervisor, CONNECTION_HEARTBEAT, CloseReason, ConnectionReport,
    ConnectionStates, EventSink, GatewayEvent, SharedBot, SharedClaims, SharedSession,
    StoreBotRegistry, StoreConnectionStates, StoreSharedClaims, SupervisorEvent, SupervisorOptions,
};
pub use tables::render_tables;
pub use typing::{TYPING_INTERVAL, TypingGuard, start_typing};

/// Channel kind reported in [`agents_core::channel::ConversationRef`].
pub const KIND: &str = "discord";

/// Output-format hint for the system prompt of runs that reply in Discord
/// (discord-markdown-tables design D2). Static, so the prompt stays
/// cacheable.
pub const FORMAT_HINT: &str = "- Replies are shown in Discord, which does not render Markdown \
tables. Prefer bullet lists for tabular data, one item per row (for example \
`- **2330 TSMC**: close 1,050, +1.2%`). If the user asks for a table or one is essential, write \
a plain Markdown table and do not wrap it in a code block: the platform converts it into an \
aligned code block. Headings, bold, italics, lists, links and code blocks render normally.";
