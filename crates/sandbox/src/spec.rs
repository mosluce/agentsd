//! Pure construction of the container definition for one run.
//!
//! Everything that decides what a run container can see and do lives here,
//! so the isolation and security settings can be unit-tested without an
//! engine.

use std::collections::HashMap;
use std::path::Path;

use agents_core::sandbox::{NetworkMode, WORKSPACE_MOUNT};
use agents_core::{AgentId, AgentSpec, ResourceLimits, RunId};
use bollard::models::{
    ContainerCreateBody, EndpointSettings, HostConfig, Mount, MountTmpfsOptions, MountType,
    NetworkingConfig, ResourcesUlimits,
};

use crate::SandboxConfig;

/// Label present on every resource the platform creates.
pub const LABEL_MANAGED: &str = "agents-hosting.managed";
/// Label carrying [`SandboxConfig::instance`].
pub const LABEL_INSTANCE: &str = "agents-hosting.instance";
/// Label carrying the owning tenant's id ([`agents_core::TenantId`]).
pub const LABEL_TENANT: &str = "agents-hosting.tenant-id";
/// Label carrying the agent's internal key ([`agents_core::AgentKey`]).
pub const LABEL_AGENT_KEY: &str = "agents-hosting.agent-key";
/// Label carrying the agent's tenant-local slug. For people reading
/// `docker ps` only: slugs are not unique across tenants and can be
/// renamed, so no filter or cleanup ever selects containers by it (use
/// [`LABEL_TENANT`], [`LABEL_AGENT_KEY`] or [`LABEL_RUN`] instead).
pub const LABEL_AGENT: &str = "agents-hosting.agent-id";
/// Label carrying the run id ([`RunId`]).
pub const LABEL_RUN: &str = "agents-hosting.run-id";

pub(crate) fn run_labels(
    config: &SandboxConfig,
    agent: &AgentSpec,
    run_id: RunId,
) -> HashMap<String, String> {
    HashMap::from([
        (LABEL_MANAGED.to_owned(), "true".to_owned()),
        (LABEL_INSTANCE.to_owned(), config.instance.clone()),
        (LABEL_TENANT.to_owned(), agent.tenant_id.to_string()),
        (LABEL_AGENT_KEY.to_owned(), agent.key.to_string()),
        (LABEL_AGENT.to_owned(), agent.id.to_string()),
        (LABEL_RUN.to_owned(), run_id.to_string()),
    ])
}

fn bind(source: &Path, target: &str, read_only: bool) -> Mount {
    Mount {
        typ: Some(MountType::BIND),
        source: Some(source.to_string_lossy().into_owned()),
        target: Some(target.to_owned()),
        read_only: Some(read_only),
        ..Default::default()
    }
}

/// Host tasks a gVisor sandbox needs besides the agent's own (sentry, gofer,
/// init and the container's main process). Measured with runsc
/// release-20261026.0 (systrap): an idle tool container uses about 34.
pub(crate) const GVISOR_HOST_PIDS_OVERHEAD: i64 = 64;
/// Host tasks per agent task under gVisor's systrap platform (every
/// application thread is backed by a stub thread on the host). Measured:
/// about 2.
pub(crate) const GVISOR_HOST_PIDS_PER_TASK: i64 = 3;

/// Whether `runtime` is gVisor.
pub(crate) fn is_gvisor(runtime: &str) -> bool {
    runtime.starts_with("runsc")
}

/// Size limit of the container's `/tmp` tmpfs.
///
/// - runc: half the memory limit. tmpfs pages are charged to the
///   container's memory cgroup but belong to no process, so the OOM killer
///   cannot free them: a `/tmp` filled up to the memory limit leaves every
///   new exec (even `rm`) to be OOM-killed while it starts, and the sandbox
///   is stuck until it ends. With the cap, filling `/tmp` fails with
///   `ENOSPC` and the rest of the limit stays usable.
/// - gVisor: none (the tmpfs default). Filling `/tmp` up to the memory
///   limit ends the whole sandbox, which the next exec starts again with an
///   empty `/tmp`; the sentry's own memory also counts against the limit,
///   so a fixed share for `/tmp` would leave small limits too little room.
pub(crate) fn tmp_size_bytes(limits: &ResourceLimits, runtime: &str) -> Option<i64> {
    if is_gvisor(runtime) {
        return None;
    }
    let memory = limits.memory_mb.saturating_mul(1024 * 1024);
    Some(i64::try_from(memory / 2).unwrap_or(i64::MAX))
}

/// Map [`ResourceLimits`] onto the engine's resource fields for `runtime`.
///
/// The pids limit differs by runtime:
/// - runc: the container's pids cgroup counts the agent's processes and
///   threads directly.
/// - gVisor: the host pids cgroup also counts the sandbox's own tasks and
///   about two host tasks per agent task, and exceeding it crashes the whole
///   sandbox instead of failing one `fork`. The agent's limit is therefore
///   enforced inside the sandbox as `RLIMIT_NPROC` (gVisor accounts it per
///   sandbox; every process there runs as the same uid), so `fork` and
///   thread creation fail with `EAGAIN` as under runc, and the host cgroup
///   gets a proportionally larger limit as a backstop. (Under runc
///   `RLIMIT_NPROC` would count every host process of the uid, across
///   containers, so it is not used there.)
pub(crate) fn apply_limits(host: &mut HostConfig, limits: &ResourceLimits, runtime: &str) {
    let memory = i64::try_from(limits.memory_mb.saturating_mul(1024 * 1024)).unwrap_or(i64::MAX);
    host.nano_cpus = Some((limits.cpus * 1e9).round() as i64);
    host.memory = Some(memory);
    // Equal to `memory`: no swap, so exceeding the limit triggers the OOM killer.
    host.memory_swap = Some(memory);
    if is_gvisor(runtime) {
        host.pids_limit = Some(
            limits
                .pids
                .saturating_mul(GVISOR_HOST_PIDS_PER_TASK)
                .saturating_add(GVISOR_HOST_PIDS_OVERHEAD),
        );
        host.ulimits = Some(vec![ResourcesUlimits {
            name: Some("nproc".to_owned()),
            soft: Some(limits.pids),
            hard: Some(limits.pids),
        }]);
    } else {
        host.pids_limit = Some(limits.pids);
    }
}

/// Command of a tool container's main process: it only keeps the container
/// alive; every tool call is a separate exec.
/// Login name exposed to tools through `USER` / `LOGNAME`.
pub(crate) const TOOL_USER_NAME: &str = "agent";

pub(crate) const TOOL_CONTAINER_CMD: [&str; 2] = ["sleep", "infinity"];
/// `HOME` inside a tool container. The root filesystem (including the
/// image's `/home/agent`) is read-only and there is no home volume, so tools
/// that write under `$HOME` (git, pip, ...) use the per-run tmpfs instead.
pub(crate) const TOOL_HOME: &str = "/tmp";

/// Environment variable read by Docker's init (`tini`, `init: true`).
pub(crate) const INIT_VERBOSITY_ENV: &str = "TINI_VERBOSITY";

/// Environment of a tool container. Under gVisor the init also logs (to the
/// container's log) how the keep-alive process ended: when the agent
/// kills it, the container ends with SIGKILL's exit code exactly like a
/// sandbox killed by the memory limit, and this line is what tells the two
/// apart (see `tool::KEEP_ALIVE_KILLED_LOG`). runc is unchanged: there the
/// engine's `OOMKilled` alone decides.
fn tool_container_env(runtime: &str) -> Vec<String> {
    let mut env = vec![
        format!("HOME={TOOL_HOME}"),
        format!("USER={TOOL_USER_NAME}"),
        format!("LOGNAME={TOOL_USER_NAME}"),
    ];
    if is_gvisor(runtime) {
        // 2 = INFO: "Spawned child process ..." and "Main child exited ...",
        // once per container start; nothing per reaped process.
        env.push(format!("{INIT_VERBOSITY_ENV}=2"));
    }
    env
}

/// Name of a tool container. The random suffix keeps a retried start of the
/// same run from colliding with a container still being removed.
pub(crate) fn tool_container_name(agent: &AgentId, run_id: RunId) -> String {
    let suffix = &uuid::Uuid::new_v4().simple().to_string()[..8];
    format!("agents-{agent}-{run_id}-{suffix}")
}

/// Where the platform's resolver file is mounted (read-only).
pub(crate) const RESOLV_CONF_TARGET: &str = "/etc/resolv.conf";

/// Mount `resolv_conf` (a platform-written file naming reachable DNS
/// servers) read-only over the container's `/etc/resolv.conf`.
///
/// Used for egress sandboxes under gVisor: on a user-defined bridge Docker
/// points `/etc/resolv.conf` at its embedded resolver `127.0.0.11`, which is
/// reached through NAT rules and a socket in the container's network
/// namespace. gVisor's own network stack (`--network=sandbox`) handles the
/// container's traffic instead, so neither is visible and name resolution
/// fails. Docker skips its own `/etc/resolv.conf` when a mount targets it.
pub(crate) fn mount_resolv_conf(body: &mut ContainerCreateBody, resolv_conf: &Path) {
    if let Some(mounts) = body.host_config.as_mut().and_then(|h| h.mounts.as_mut()) {
        mounts.push(bind(resolv_conf, RESOLV_CONF_TARGET, true));
    }
}

/// Container definition for the tool sandbox of one run of `agent`
/// (agent-tool-loop design D7 / D8).
///
/// No home volume, no platform files, and no network unless `network` is
/// [`NetworkMode::Egress`] (see also [`mount_resolv_conf`]).
pub(crate) fn tool_container_body(
    config: &SandboxConfig,
    agent: &AgentSpec,
    run_id: RunId,
    workspace: &Path,
    user: &str,
    network: NetworkMode,
) -> ContainerCreateBody {
    let mounts = vec![
        bind(workspace, WORKSPACE_MOUNT, false),
        Mount {
            typ: Some(MountType::TMPFS),
            target: Some("/tmp".to_owned()),
            tmpfs_options: Some(MountTmpfsOptions {
                mode: Some(0o1777),
                size_bytes: tmp_size_bytes(&agent.resources, &config.runtime),
                ..Default::default()
            }),
            ..Default::default()
        },
    ];
    let (network_mode, networking_config) = match network {
        NetworkMode::None => ("none".to_owned(), None),
        NetworkMode::Egress => (
            config.network.clone(),
            Some(NetworkingConfig {
                endpoints_config: Some(HashMap::from([(
                    config.network.clone(),
                    EndpointSettings::default(),
                )])),
            }),
        ),
    };
    let mut host = HostConfig {
        mounts: Some(mounts),
        network_mode: Some(network_mode),
        cap_drop: Some(vec!["ALL".to_owned()]),
        security_opt: Some(vec!["no-new-privileges".to_owned()]),
        readonly_rootfs: Some(true),
        privileged: Some(false),
        // Reaps the zombies of killed exec processes.
        init: Some(true),
        // gVisor (`runsc`) unless the operator explicitly chose `runc`.
        runtime: Some(config.runtime.clone()),
        ..Default::default()
    };
    apply_limits(&mut host, &agent.resources, &config.runtime);

    ContainerCreateBody {
        image: Some(config.image.clone()),
        cmd: Some(TOOL_CONTAINER_CMD.iter().map(|s| (*s).to_owned()).collect()),
        // The container uid usually has no passwd entry (it is the
        // platform's own uid); USER / LOGNAME let `getpass.getuser()` and
        // similar lookups work without one.
        env: Some(tool_container_env(&config.runtime)),
        user: Some(user.to_owned()),
        working_dir: Some(WORKSPACE_MOUNT.to_owned()),
        labels: Some(run_labels(config, agent, run_id)),
        tty: Some(false),
        attach_stdout: Some(false),
        attach_stderr: Some(false),
        attach_stdin: Some(false),
        open_stdin: Some(false),
        host_config: Some(host),
        networking_config,
        ..Default::default()
    }
}

#[cfg(test)]
mod tool_tests {
    use agents_core::testing::agent_spec;

    use super::*;

    fn body(network: NetworkMode) -> ContainerCreateBody {
        body_with(&SandboxConfig::new("agents-tools:1", "/data"), network)
    }

    fn body_with(config: &SandboxConfig, network: NetworkMode) -> ContainerCreateBody {
        let mut agent = agent_spec("agent-a");
        agent.resources = ResourceLimits {
            cpus: 0.5,
            memory_mb: 128,
            pids: 32,
        };
        tool_container_body(
            config,
            &agent,
            RunId::new(),
            Path::new("/data/agents/agent-a/workspace"),
            "501:20",
            network,
        )
    }

    #[test]
    fn hardened_long_lived_container() {
        let b = body(NetworkMode::None);
        let host = b.host_config.as_ref().unwrap();
        assert_eq!(host.cap_drop.as_deref(), Some(&["ALL".to_owned()][..]));
        assert_eq!(
            host.security_opt.as_deref(),
            Some(&["no-new-privileges".to_owned()][..])
        );
        assert_eq!(host.readonly_rootfs, Some(true));
        assert_eq!(host.privileged, Some(false));
        assert_eq!(host.init, Some(true));
        assert_eq!(host.nano_cpus, Some(500_000_000));
        assert_eq!(host.memory, Some(128 * 1024 * 1024));
        assert_eq!(host.memory_swap, host.memory);
        // Default runtime is gVisor: see `pids_limit_depends_on_the_runtime`.
        assert_eq!(
            host.pids_limit,
            Some(32 * GVISOR_HOST_PIDS_PER_TASK + GVISOR_HOST_PIDS_OVERHEAD)
        );
        assert_eq!(b.user.as_deref(), Some("501:20"));
        assert_eq!(b.working_dir.as_deref(), Some(WORKSPACE_MOUNT));
        assert_eq!(
            b.cmd.as_deref(),
            Some(&["sleep".to_owned(), "infinity".to_owned()][..])
        );
        assert_eq!(
            b.env.as_deref(),
            Some(
                &[
                    "HOME=/tmp".to_owned(),
                    "USER=agent".to_owned(),
                    "LOGNAME=agent".to_owned(),
                    "TINI_VERBOSITY=2".to_owned()
                ][..]
            )
        );
        let labels = b.labels.as_ref().unwrap();
        assert_eq!(labels[LABEL_MANAGED], "true");
        assert_eq!(labels[LABEL_AGENT], "agent-a");
        assert!(labels.contains_key(LABEL_RUN));
    }

    /// The runtime is set together with every hardening option, for both
    /// network modes and both runtimes (gvisor-sandbox 2.1).
    #[test]
    fn runtime_is_set_alongside_hardening_options() {
        for runtime in ["runsc", "runc"] {
            for network in [NetworkMode::None, NetworkMode::Egress] {
                let mut config = SandboxConfig::new("agents-tools:1", "/data");
                config.runtime = runtime.to_owned();
                let b = body_with(&config, network);
                let host = b.host_config.as_ref().unwrap();
                assert_eq!(host.runtime.as_deref(), Some(runtime));
                assert_eq!(host.cap_drop.as_deref(), Some(&["ALL".to_owned()][..]));
                assert_eq!(
                    host.security_opt.as_deref(),
                    Some(&["no-new-privileges".to_owned()][..])
                );
                assert_eq!(host.readonly_rootfs, Some(true));
                assert_eq!(host.privileged, Some(false));
                assert_eq!(host.init, Some(true));
                let tmpfs = host
                    .mounts
                    .as_deref()
                    .unwrap()
                    .iter()
                    .find(|m| m.target.as_deref() == Some("/tmp"))
                    .expect("tmpfs /tmp");
                assert_eq!(tmpfs.typ, Some(MountType::TMPFS));
                let size = tmpfs.tmpfs_options.as_ref().unwrap().size_bytes;
                if is_gvisor(runtime) {
                    assert_eq!(size, None);
                } else {
                    // Half of the 128 MiB memory limit.
                    assert_eq!(size, Some(64 * 1024 * 1024));
                }
                let expected_network = match network {
                    NetworkMode::None => "none",
                    NetworkMode::Egress => "agents-net",
                };
                assert_eq!(host.network_mode.as_deref(), Some(expected_network));
            }
        }
    }

    /// runc: the pids cgroup is the agent's limit, no rlimit. gVisor: the
    /// agent's limit is RLIMIT_NPROC inside the sandbox and the host pids
    /// cgroup leaves room for the sandbox's own tasks.
    #[test]
    fn pids_limit_depends_on_the_runtime() {
        let mut config = SandboxConfig::new("agents-tools:1", "/data");
        config.runtime = "runc".to_owned();
        let b = body_with(&config, NetworkMode::None);
        let host = b.host_config.as_ref().unwrap();
        assert_eq!(host.pids_limit, Some(32));
        assert!(host.ulimits.is_none());

        config.runtime = "runsc".to_owned();
        let b = body_with(&config, NetworkMode::None);
        let host = b.host_config.as_ref().unwrap();
        assert_eq!(
            host.pids_limit,
            Some(32 * GVISOR_HOST_PIDS_PER_TASK + GVISOR_HOST_PIDS_OVERHEAD)
        );
        let ulimits = host.ulimits.as_deref().unwrap();
        assert_eq!(ulimits.len(), 1);
        assert_eq!(ulimits[0].name.as_deref(), Some("nproc"));
        assert_eq!((ulimits[0].soft, ulimits[0].hard), (Some(32), Some(32)));
        // Memory and CPU are the same for both runtimes.
        assert_eq!(host.memory, Some(128 * 1024 * 1024));
        assert_eq!(host.nano_cpus, Some(500_000_000));
    }

    /// Only gVisor's init logs how the keep-alive process ended; runc
    /// containers get exactly the tool environment.
    #[test]
    fn init_verbosity_only_under_gvisor() {
        let mut config = SandboxConfig::new("agents-tools:1", "/data");
        config.runtime = "runc".to_owned();
        let env = body_with(&config, NetworkMode::None).env.unwrap();
        assert_eq!(env, ["HOME=/tmp", "USER=agent", "LOGNAME=agent"]);
        config.runtime = "runsc".to_owned();
        let env = body_with(&config, NetworkMode::None).env.unwrap();
        assert_eq!(env.last().map(String::as_str), Some("TINI_VERBOSITY=2"));
    }

    #[test]
    fn resolv_conf_is_mounted_read_only() {
        let mut b = body(NetworkMode::Egress);
        mount_resolv_conf(&mut b, Path::new("/data/sandbox/resolv.conf"));
        let mounts = b.host_config.unwrap().mounts.unwrap();
        assert_eq!(mounts.len(), 3);
        let m = &mounts[2];
        assert_eq!(m.typ, Some(MountType::BIND));
        assert_eq!(m.source.as_deref(), Some("/data/sandbox/resolv.conf"));
        assert_eq!(m.target.as_deref(), Some("/etc/resolv.conf"));
        assert_eq!(m.read_only, Some(true));
    }

    #[test]
    fn default_runtime_is_gvisor() {
        let b = body(NetworkMode::None);
        assert_eq!(
            b.host_config.as_ref().unwrap().runtime.as_deref(),
            Some("runsc")
        );
    }

    #[test]
    fn labels_identify_instance_tenant_agent_key_and_run() {
        let mut config = SandboxConfig::new("agents-tools:1", "/data");
        config.instance = "inst-1".to_owned();
        let tenant = agents_core::TenantId::random();
        let slug = AgentId::new("writer").unwrap();
        let mut agent = agent_spec("writer");
        agent.tenant_id = tenant;
        agent.key = agents_core::AgentKey::derive(tenant, &slug);
        let run = RunId::new();
        let labels = tool_container_body(
            &config,
            &agent,
            run,
            Path::new("/w"),
            "1000:1000",
            NetworkMode::None,
        )
        .labels
        .unwrap();
        assert_eq!(labels.len(), 6, "{labels:?}");
        assert_eq!(labels[LABEL_MANAGED], "true");
        assert_eq!(labels[LABEL_INSTANCE], "inst-1");
        assert_eq!(labels[LABEL_TENANT], tenant.to_string());
        assert_eq!(labels[LABEL_AGENT_KEY], agent.key.to_string());
        assert_eq!(labels[LABEL_AGENT], "writer");
        assert_eq!(labels[LABEL_RUN], run.to_string());

        // The same slug in another tenant: same display label, different
        // tenant and key labels.
        let other = agents_core::TenantId::random();
        agent.tenant_id = other;
        agent.key = agents_core::AgentKey::derive(other, &slug);
        let labels_b = tool_container_body(
            &config,
            &agent,
            run,
            Path::new("/w"),
            "1000:1000",
            NetworkMode::None,
        )
        .labels
        .unwrap();
        assert_eq!(labels_b[LABEL_AGENT], labels[LABEL_AGENT]);
        assert_ne!(labels_b[LABEL_TENANT], labels[LABEL_TENANT]);
        assert_ne!(labels_b[LABEL_AGENT_KEY], labels[LABEL_AGENT_KEY]);
    }

    #[test]
    fn mounts_only_workspace_and_tmp() {
        let b = body(NetworkMode::Egress);
        let host = b.host_config.as_ref().unwrap();
        let summary: Vec<_> = host
            .mounts
            .as_deref()
            .unwrap()
            .iter()
            .map(|m| (m.typ, m.source.as_deref(), m.target.as_deref().unwrap()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (
                    Some(MountType::BIND),
                    Some("/data/agents/agent-a/workspace"),
                    "/workspace"
                ),
                (Some(MountType::TMPFS), None, "/tmp"),
            ]
        );
        assert!(host.binds.is_none());
        assert!(host.volumes_from.is_none());
    }

    #[test]
    fn no_network_by_default_egress_joins_platform_network() {
        let b = body(NetworkMode::None);
        assert_eq!(
            b.host_config.as_ref().unwrap().network_mode.as_deref(),
            Some("none")
        );
        assert!(b.networking_config.is_none());

        let b = body(NetworkMode::Egress);
        assert_eq!(
            b.host_config.as_ref().unwrap().network_mode.as_deref(),
            Some("agents-net")
        );
        let endpoints = b.networking_config.unwrap().endpoints_config.unwrap();
        assert!(endpoints.contains_key("agents-net"));
    }

    #[test]
    fn tool_container_names_are_unique_per_start() {
        let agent = AgentId::new("a").unwrap();
        let run = RunId::new();
        let (x, y) = (
            tool_container_name(&agent, run),
            tool_container_name(&agent, run),
        );
        assert_ne!(x, y);
        assert!(x.starts_with(&format!("agents-a-{run}-")));
    }
}
