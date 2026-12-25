//! agentsd: self-hosted multi-agent platform daemon and admin CLI.
//!
//! The binary (`main.rs`) only parses the command line; the wiring lives
//! here so it can be tested without Discord:
//!
//! - [`app`]: `agentsd run`, its startup checks, assembly from the database
//!   and graceful shutdown.
//! - [`ingress`]: `agentsd ingress`, the process that receives Discord and
//!   LINE events into the inbound queue; [`ingress_events`] feeds it tenant
//!   changes, [`inbound`] is the worker's consumer of the queue.
//! - [`runner`]: runs agents through the platform's tool loop (shared by
//!   chat and schedules).
//! - [`chat`]: the chat path (a tenant's inbound message → agent run →
//!   reply through the tenant's bot).
//! - [`platform`]: per-tenant channels and bot services, the scheduler's
//!   agents and gate.
//! - [`progress`]: the progress message of a chat run (renderer driven by
//!   the tool loop's run events).
//! - [`proposals`]: schedule proposal cards in Discord (posting, button
//!   decisions per tenant, updates for console decisions and expiry).
//! - [`events`]: tenant changes from the console and the `tenant_events`
//!   log, dispatched to the bots and the runner.
//! - [`schedule_tools`]: the agents' schedule tools (list, pause, propose)
//!   offered to chat runs.
//! - [`skill_tools`]: the agents' skill tools (read; write, history and
//!   revert for tenant members in chat).
//! - [`skill_notices`]: direct messages to the owners after a skill was
//!   changed in chat.
//! - [`sweep`]: the periodic removal of containers no active run owns and
//!   the audit log prune.
//! - [`backends`]: `/schedule` and `/drive` backends of the Discord adapter.
//! - [`line`]: the shared LINE official account (start-up, handlers,
//!   console view, the schedule delivery check).
//! - [`messages`]: user-facing texts.
//! - [`admin`]: the operator CLI (`agentsd invite | tenant | usage`).
//! - [`account_cli`]: `agentsd account show | reset-2fa` (console 2FA).
//! - [`preflight`]: `agentsd preflight`, the startup checks of `run` on a
//!   given data directory without side effects, optionally serving the
//!   console on a loopback address.
//! - [`run_show`]: `agentsd run show`, one run's record, usage and trace.
//! - [`usage`]: date-range and cost formatting helpers of the CLI.

pub mod account_cli;
pub mod admin;
pub mod app;
pub mod backends;
pub mod chat;
pub mod console_chat;
pub mod drive_sharing_tools;
pub mod events;
pub mod github_console;
pub mod google_console;
pub mod images;
pub mod inbound;
pub mod ingress;
pub mod ingress_events;
pub mod line;
pub mod messages;
pub mod platform;
pub mod preflight;
pub mod progress;
pub mod proposals;
pub mod run_show;
pub mod runner;
pub mod schedule_tools;
pub mod skill_notices;
pub mod skill_tools;
pub mod staging_smoke;
pub mod sweep;
pub mod testing_cli;
pub mod usage;
