//! agents-sandbox: the tool sandbox of the agent loop (design D7 / D8).
//!
//! - [`DockerToolSandbox`] implements [`agents_core::sandbox::ToolSandbox`]:
//!   one long-lived, locked-down container per run from the tool image, one
//!   Docker exec per tool call, no network unless the agent asks for egress,
//!   no home volume and no platform files (egress sandboxes under gVisor get
//!   only a read-only resolver file, one shared by the whole platform at
//!   `<data_dir>/sandbox/resolv.conf` with resolver lines only, see
//!   `resolv`). The agent's workspace
//!   is at `/workspace`, plus a tmpfs `/tmp`.
//! - Every run container carries the labels [`LABEL_MANAGED`],
//!   [`LABEL_INSTANCE`], [`LABEL_TENANT`], [`LABEL_AGENT_KEY`], [`LABEL_RUN`]
//!   (selection) and [`LABEL_AGENT`] (the slug, display only). Deletion
//!   cleanup selects by tenant / agent key, the periodic orphan sweep by
//!   instance and run id.

mod config;
mod docker;
pub mod egress;
mod error;
mod identity;
mod network;
pub use network::bridge_interface;
mod resolv;
mod spec;
mod tool;

pub use config::{
    DEFAULT_NETWORK, DEFAULT_RUNTIME, DEFAULT_USER, SandboxConfig, TEST_RUNTIME_ENV, test_runtime,
};
pub use egress::{AssumeEgressIsolated, EgressProbe, Reach};
pub use identity::{ContainerUser, HOST_PASSWD, host_account_warning};
pub use spec::{
    LABEL_AGENT, LABEL_AGENT_KEY, LABEL_INSTANCE, LABEL_MANAGED, LABEL_RUN, LABEL_TENANT,
};
pub use tool::{
    DockerSession, DockerToolSandbox, EXEC_MARKER_ENV, SANDBOX_ENDED_NOTE, SANDBOX_RESTARTED_NOTE,
    SANDBOX_STOPPED_NOTE,
};
