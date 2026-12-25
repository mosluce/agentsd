//! [`ToolSandbox`] on the Docker Engine API (agent-tool-loop design D7/D8).
//!
//! One long-lived container per run (`sleep infinity` under init), one
//! Docker exec per tool call, the container removed when the run ends.

use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use std::sync::Arc;

use agents_core::sandbox::{
    EgressStatus, EgressStatusSource, ExecRequest, NetworkMode, SandboxError, SandboxSession,
    Termination, ToolExecOutput, ToolSandbox,
};
use agents_core::{AgentKey, AgentSpec, RunId, TenantId};
use async_trait::async_trait;
use bollard::Docker;
use bollard::container::LogOutput;
use bollard::exec::{CreateExecOptions, StartExecOptions, StartExecResults};
use bollard::query_parameters::{CreateContainerOptionsBuilder, LogsOptionsBuilder};
use futures::{Stream, StreamExt};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, OnceCell, watch};

use crate::SandboxConfig;
use crate::docker::{
    OOM_RECHECK_DELAY, OOM_RECHECKS, RemoveOnDrop, SIGKILL_EXIT, agent_selector, classify_exit,
    remove_container, remove_instance_containers, remove_labelled, run_selector, sweep_orphans,
    tenant_selector,
};
use crate::egress::{self, DockerEgressProbe, EgressProbe};
use crate::error::map_err;
use crate::identity::{self, ContainerUser};
use crate::network;
use crate::resolv;
use crate::spec;

/// Environment variable carrying a per-exec marker. Every process started by
/// one exec inherits it, which lets the platform find and kill the whole
/// process tree of a timed-out exec from inside the container (Docker has no
/// API to kill an exec). Processes that clear their environment are still
/// found through the exec's root process (see [`EXEC_WRAPPER`]).
pub const EXEC_MARKER_ENV: &str = "AGENTS_EXEC_ID";

/// How long to keep reading output after a timed-out exec was killed.
const EXEC_DRAIN_TIMEOUT: Duration = Duration::from_secs(3);
/// Upper bound for a helper exec (killing a timed-out exec, OOM check).
const HELPER_TIMEOUT: Duration = Duration::from_secs(5);
/// How long to wait for the engine to report an exec's exit code after its
/// output ended.
const EXIT_CODE_WAIT: Duration = Duration::from_secs(2);
/// How long to wait for the engine to see the container stop after an exec
/// ended without a usable exit code (gVisor: the sandbox ended under it).
const CONTAINER_END_WAIT: Duration = Duration::from_secs(2);
/// Exit code the engine reports for an exec whose gVisor sandbox ended while
/// it ran (`containerManager.WaitPID` failed).
const SANDBOX_LOST_EXIT: i64 = 128;

/// How long to wait for the engine to see the container stop after an exec
/// ended with SIGKILL under gVisor while its sandbox survived it (the
/// agent killed the container's keep-alive process; see
/// [`DockerSession::container_end`]), or under runc when the container's
/// OOM counter could not be read after such an exec (the container is
/// stopping).
const KEEP_ALIVE_END_WAIT: Duration = Duration::from_secs(1);
/// Line Docker's init (`tini`, at `TINI_VERBOSITY=2`, set for gVisor
/// containers) writes to the container's log when the keep-alive process
/// ends through a signal, right before the init itself exits. A gVisor
/// sandbox killed by the memory limit never writes it: the host kernel kills
/// the whole sandbox, init included.
const KEEP_ALIVE_KILLED_LOG: &str = "tini (1)] Main child exited with signal";
/// Container log lines (from the end) searched for [`KEEP_ALIVE_KILLED_LOG`].
/// The init writes it last; nothing of the container runs after it.
const KEEP_ALIVE_LOG_TAIL: &str = "32";

/// Added to the stderr of the exec during which the memory limit ended the
/// whole sandbox (gVisor), or to the next exec's stderr when that happened
/// between execs (e.g. through a background process).
pub const SANDBOX_ENDED_NOTE: &str = "[sandbox] the sandbox exceeded its memory limit and was \
stopped; it is started again for the next command. Files in /workspace are kept; /tmp and \
background processes are gone.";
/// Added to the stderr of the exec during which the container stopped
/// because a process of the agent killed its keep-alive process (e.g.
/// `kill -9 -1`). Not a memory limit.
pub const SANDBOX_STOPPED_NOTE: &str = "[sandbox] the sandbox stopped while the command was \
running because its keep-alive process was killed (e.g. by `kill -9 -1`); it is started again \
for the next command. Files in /workspace are kept; /tmp and background processes are gone.";
/// Added to the stderr of the first exec after the container stopped for a
/// reason other than its memory limit and was started again.
pub const SANDBOX_RESTARTED_NOTE: &str = "[sandbox] the sandbox had stopped and was started \
again. Files in /workspace are kept; /tmp and background processes are gone.";

/// Every exec runs its argv through this POSIX sh wrapper (argv follows as
/// `"$@"`). Before `exec`ing the command (same pid, no extra process), it
/// records in `/tmp/.agents-exec-<marker>` the exec's root pid and the
/// container's cgroup `oom_kill` counter (v2, else v1; `-` if unreadable):
/// - the root pid lets [`KILL_SCRIPT`] find the process tree even when the
///   command clears its environment (`env -i`), which drops the marker;
/// - the counter lets the platform tell whether *this* exec was OOM-killed,
///   which the engine's container-wide, sticky `OOMKilled` flag cannot.
///
/// Files of finished execs are removed by the next exec (builtins only,
/// except `rm` for such a stale file).
const EXEC_WRAPPER: &str = r#"for f in /tmp/.agents-exec-*; do
  [ -f "$f" ] || continue
  read -r p _ < "$f" 2>/dev/null || continue
  [ -d "/proc/$p" ] || rm -f "$f"
done
n=-
for c in /sys/fs/cgroup/memory.events /sys/fs/cgroup/memory/memory.oom_control; do
  [ -r "$c" ] || continue
  while read -r k v; do [ "$k" = oom_kill ] && n=$v; done < "$c"
  break
done
{ echo "$$ $n" > "/tmp/.agents-exec-$AGENTS_EXEC_ID"; } 2>/dev/null
exec "$@""#;

/// Kills the process tree of the exec whose marker is given as `$1`: its
/// root process (from the wrapper's file, if it is still an exec root, i.e.
/// its parent is outside the container; when `$2` is `sole` the exec is the
/// only user exec running, so every exec root except pid 1 and this script
/// is taken, which needs no agent-writable state), every process carrying the marker
/// in its environment, and all their descendants. The whole set is first
/// frozen (SIGSTOP) so that no process can react to the death of another
/// (e.g. a shell moving on to its next command), then killed. Repeated a few
/// times to catch processes forked during the sweep. Uses only POSIX sh,
/// `tr`, `grep`, `kill` and `rm`.
const KILL_SCRIPT: &str = r#"f="/tmp/.agents-exec-$1"
root=
[ -r "$f" ] && read -r root _ < "$f"
ppid() { pp=; while IFS=': 	' read -r k v _; do [ "$k" = PPid ] && { pp=$v; return 0; }; done < "/proc/$1/status"; } 2>/dev/null
for _ in 1 2 3; do
  set=" "
  if [ -n "$root" ] && [ "$root" != 1 ] && [ "$root" != "$$" ]; then
    ppid "$root"
    [ "$pp" = 0 ] && set=" $root "
  fi
  if [ "$2" = sole ]; then
    for d in /proc/[0-9]*; do
      p=${d#/proc/}
      [ "$p" = 1 ] || [ "$p" = "$$" ] && continue
      ppid "$p"
      [ "$pp" = 0 ] && case "$set" in *" $p "*) ;; *) set="$set$p " ;; esac
    done
  fi
  for d in /proc/[0-9]*; do
    if tr '\0' '\n' < "$d/environ" 2>/dev/null | grep -qx "AGENTS_EXEC_ID=$1"; then
      set="$set${d#/proc/} "
    fi
  done
  changed=1
  while [ "$changed" = 1 ]; do
    changed=0
    for d in /proc/[0-9]*; do
      p=${d#/proc/}
      case "$set" in *" $p "*) continue ;; esac
      ppid "$p"
      [ -n "$pp" ] || continue
      case "$set" in *" $pp "*) set="$set$p "; changed=1 ;; esac
    done
  done
  pids=
  for p in $set; do
    [ "$p" != "$$" ] && [ "$p" != 1 ] && pids="$pids $p"
  done
  [ -z "$pids" ] && break
  kill -STOP $pids 2>/dev/null
  kill -KILL $pids 2>/dev/null
done
rm -f "$f"
exit 0"#;

/// Prints `<oom_kill counter at exec start> <counter now>` for the exec
/// whose marker is `$1` (`-` for an unknown value).
const OOM_CHECK_SCRIPT: &str = r#"b=-
[ -r "/tmp/.agents-exec-$1" ] && read -r _ b < "/tmp/.agents-exec-$1"
n=-
for c in /sys/fs/cgroup/memory.events /sys/fs/cgroup/memory/memory.oom_control; do
  [ -r "$c" ] || continue
  while read -r k v; do [ "$k" = oom_kill ] && n=$v; done < "$c"
  break
done
echo "$b $n""#;

/// A Docker timestamp (RFC 3339, UTC, e.g. `2026-11-02T14:05:21.2034863Z`)
/// as a key that orders like the time: `(seconds part, nanoseconds)`.
/// `None` for anything else (then nothing is compared).
fn timestamp_key(ts: &str) -> Option<(&str, u32)> {
    let ts = ts.strip_suffix('Z')?;
    let (secs, frac) = ts.split_once('.').unwrap_or((ts, ""));
    let valid = secs.len() == 19
        && secs.bytes().enumerate().all(|(i, b)| match i {
            4 | 7 => b == b'-',
            10 => b == b'T',
            13 | 16 => b == b':',
            _ => b.is_ascii_digit(),
        });
    if !valid || frac.len() > 9 || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let nanos = format!("{frac:0<9}").parse().ok()?;
    Some((secs, nanos))
}

/// Whether `line` of the container's log (with the engine's timestamp in
/// front) is the init's [`KEEP_ALIVE_KILLED_LOG`], written at or after
/// `started_at` (the start of the container's current life; lines of
/// earlier lives do not count).
fn is_keep_alive_kill(line: &str, started_at: (&str, u32)) -> bool {
    let Some((ts, rest)) = line.split_once(' ') else {
        return false;
    };
    timestamp_key(ts).is_some_and(|t| t >= started_at) && rest.contains(KEEP_ALIVE_KILLED_LOG)
}

/// Parse the output of [`OOM_CHECK_SCRIPT`]: whether the container's cgroup
/// recorded an OOM kill since the exec started; `None` when unknown.
fn parse_oom_check(out: &str) -> Option<bool> {
    let mut it = out.split_whitespace().map(|v| v.parse::<u64>().ok());
    match (it.next().flatten(), it.next().flatten()) {
        (Some(before), Some(now)) => Some(now > before),
        _ => None,
    }
}

/// Starts one hardened tool container per run from [`SandboxConfig::image`]
/// (the tool image, e.g. `agents-tools:dev`).
///
/// [`SandboxConfig::max_output_bytes`] is not used: the output cap is set per
/// exec by [`ExecRequest::max_output_bytes`].
pub struct DockerToolSandbox {
    docker: Docker,
    config: SandboxConfig,
    /// Result of the egress probe ([`DockerToolSandbox::check_egress`]).
    egress: watch::Sender<EgressStatus>,
    /// Serialises egress checks; holds what the next check must know.
    egress_check: Mutex<EgressCheck>,
    /// Replaces the Docker probe (tests).
    egress_probe: Option<Arc<dyn EgressProbe>>,
    resolv_conf: OnceCell<std::path::PathBuf>,
    container_user: OnceCell<ContainerUser>,
    shutdown: watch::Sender<bool>,
}

impl DockerToolSandbox {
    /// Connect to the local engine (`DOCKER_HOST` or the default socket).
    /// This does not contact the engine; see [`ToolSandbox::health_check`].
    pub fn connect(config: SandboxConfig) -> Result<Self, SandboxError> {
        let docker = Docker::connect_with_local_defaults().map_err(|e| map_err("connect", e))?;
        Ok(Self::with_client(docker, config))
    }

    pub fn with_client(docker: Docker, config: SandboxConfig) -> Self {
        Self {
            docker,
            config,
            egress: watch::Sender::new(EgressStatus::Unchecked),
            egress_check: Mutex::new(EgressCheck::default()),
            egress_probe: None,
            resolv_conf: OnceCell::new(),
            container_user: OnceCell::new(),
            shutdown: watch::Sender::new(false),
        }
    }

    pub fn config(&self) -> &SandboxConfig {
        &self.config
    }

    /// Replace the Docker egress probe (see [`crate::egress`]); for tests,
    /// e.g. [`crate::AssumeEgressIsolated`] for tests of other features
    /// that need egress on an engine without the host firewall.
    pub fn with_egress_probe(mut self, probe: Arc<dyn EgressProbe>) -> Self {
        self.egress_probe = Some(probe);
        self
    }

    /// The last egress decision ([`EgressStatus::Unchecked`] before the
    /// first [`DockerToolSandbox::check_egress`]).
    pub fn egress_status(&self) -> EgressStatus {
        self.egress.borrow().clone()
    }

    /// Create the platform bridge network (inter-container traffic
    /// disabled) if needed and probe it (gvisor-sandbox design D7). The
    /// decision is kept for the life of the process, or until the network
    /// has to be recreated; only egress sessions are attached to the
    /// network, and only while the result is [`EgressStatus::Available`].
    /// When the probe finds blocked destinations reachable (or cannot run),
    /// the result is [`EgressStatus::Unavailable`] and an ERROR is logged
    /// once. A failure to set up the network is reported as unavailable
    /// too (with one ERROR per process), but the next egress start tries
    /// the setup again.
    pub async fn check_egress(&self) -> EgressStatus {
        self.egress_decision().await.0
    }

    /// [`DockerToolSandbox::check_egress`], with the ID of the network the
    /// decision covers. A kept decision is checked against the network
    /// that exists now: when the network was removed and created again
    /// (e.g. by an operator, with other settings and another bridge
    /// interface), it is set up and probed again before any sandbox joins
    /// it.
    async fn egress_decision(&self) -> (EgressStatus, Option<String>) {
        let mut check = self.egress_check.lock().await;
        let current = self.egress.borrow().clone();
        if current != EgressStatus::Unchecked && !check.setup_failed {
            match self
                .docker
                .inspect_network(&self.config.network, None)
                .await
            {
                Ok(n) if n.id.is_some() && n.id == check.network_id => {
                    return (current, check.network_id.clone());
                }
                Ok(_) => tracing::warn!(
                    network = %self.config.network,
                    "the egress network was replaced; it is set up and probed again"
                ),
                Err(e) => tracing::warn!(
                    network = %self.config.network,
                    error = %e,
                    "cannot inspect the egress network; it is set up and probed again"
                ),
            }
            check.network_id = None;
        }
        let info = match network::ensure_network(
            &self.docker,
            &self.config.network,
            &self.config.instance,
        )
        .await
        {
            Ok(info) => {
                check.setup_failed = false;
                info
            }
            Err(e) => {
                if check.setup_error_logged {
                    tracing::debug!(
                        network = %self.config.network,
                        error = %e,
                        "still cannot set up the egress network"
                    );
                } else {
                    check.setup_error_logged = true;
                    tracing::error!(
                        network = %self.config.network,
                        error = %e,
                        "ERROR: cannot set up the egress network; agents with internet access run \
                         without network"
                    );
                }
                let status = EgressStatus::Unavailable {
                    reason: format!("cannot set up the egress network: {e}"),
                };
                check.setup_failed = true;
                check.network_id = None;
                self.egress.send_replace(status.clone());
                return (status, None);
            }
        };
        if info.created {
            tracing::info!(network = %self.config.network, "created the egress network");
        }
        let status = match egress::probe_targets_with_lan(
            &self.config,
            info.gateway,
            egress::host_outbound_ip(),
            egress::host_default_gateway(),
        ) {
            Err(e) => egress::decide(&[], Err(e)),
            Ok(targets) => {
                let addrs: Vec<_> = targets.iter().map(|t| t.addr).collect();
                let outcome = match &self.egress_probe {
                    Some(probe) => probe.probe(&addrs).await,
                    None => match self.container_user().await {
                        Ok(user) => {
                            DockerEgressProbe {
                                docker: &self.docker,
                                config: &self.config,
                                user: user.user_spec(),
                            }
                            .run(&addrs)
                            .await
                        }
                        Err(e) => Err(format!("cannot determine the container user: {e}")),
                    },
                };
                egress::decide(&targets, outcome)
            }
        };
        match &status {
            EgressStatus::Unavailable { reason } => tracing::error!(
                network = %self.config.network,
                "ERROR: internet access for agents is DISABLED: {reason}. Agents with internet \
                 access run without network until the host firewall is installed \
                 (scripts/egress-firewall.sh, see docs/deployment.md) and agentsd is restarted."
            ),
            _ => tracing::info!(
                network = %self.config.network,
                "egress probe passed: sandboxes reach neither the host, the metadata service \
                 nor the probed private addresses"
            ),
        }
        check.network_id = info.id.clone();
        self.egress.send_replace(status.clone());
        (status, info.id)
    }

    /// The egress network vanished: forget the egress decision, so the next
    /// egress start recreates the network and probes it again. Serialised
    /// with [`DockerToolSandbox::check_egress`].
    async fn egress_network_gone(&self) {
        let _check = self.egress_check.lock().await;
        if *self.egress.borrow() != EgressStatus::Unchecked {
            tracing::warn!(network = %self.config.network, "the egress network is gone; it is recreated and probed again at the next start");
            self.egress.send_replace(EgressStatus::Unchecked);
        }
    }

    /// Kill running execs (they return [`Termination::Cancelled`]) and refuse
    /// new sessions and execs. Used on platform shutdown; the sessions must
    /// still be stopped (or are removed when dropped).
    pub fn shutdown(&self) {
        self.shutdown.send_replace(true);
    }

    /// Names of the container runtimes registered in the engine (`docker
    /// info`), sorted. Fails with [`SandboxError::Unavailable`] when the
    /// engine cannot be reached.
    pub async fn registered_runtimes(&self) -> Result<Vec<String>, SandboxError> {
        let info = self
            .docker
            .info()
            .await
            .map_err(|e| map_err("query engine info", e))?;
        let mut names: Vec<String> = info.runtimes.unwrap_or_default().into_keys().collect();
        names.sort();
        Ok(names)
    }

    /// Remove containers of this instance left behind by a previous process
    /// (e.g. after a crash, or a session dropped outside a Tokio runtime).
    /// Returns how many containers were removed.
    pub async fn cleanup_orphans(&self) -> Result<usize, SandboxError> {
        remove_instance_containers(&self.docker, &self.config.instance).await
    }

    /// The host identity tool containers run as: the platform's own uid:gid,
    /// or [`SandboxConfig::user`] when the platform runs as root (see
    /// [`ContainerUser`]). Determined once, with a probe file in
    /// [`SandboxConfig::data_dir`].
    pub async fn container_user(&self) -> Result<ContainerUser, SandboxError> {
        self.container_user
            .get_or_try_init(|| async {
                let config = self.config.clone();
                tokio::task::spawn_blocking(move || identity::resolve(&config))
                    .await
                    .map_err(|e| e.to_string())
                    .and_then(|r| r)
                    .map_err(SandboxError::Other)
            })
            .await
            .copied()
    }

    /// The resolver file mounted into egress sandboxes (see
    /// [`crate::resolv`]); written once per process.
    async fn resolv_conf(&self) -> Result<std::path::PathBuf, SandboxError> {
        self.resolv_conf
            .get_or_try_init(|| async {
                let config = self.config.clone();
                tokio::task::spawn_blocking(move || resolv::write(&config))
                    .await
                    .map_err(|e| e.to_string())
                    .and_then(|r| r)
                    .map_err(SandboxError::Other)
            })
            .await
            .cloned()
    }

    /// ID of the egress network the container `name` is attached to.
    async fn joined_network_id(&self, name: &str) -> Option<String> {
        self.docker
            .inspect_container(name, None)
            .await
            .ok()?
            .network_settings?
            .networks?
            .remove(&self.config.network)?
            .network_id
    }

    async fn prepare_workspace_as(
        &self,
        agent: &AgentSpec,
        user: ContainerUser,
    ) -> Result<std::path::PathBuf, String> {
        let dir = agent.workspace_dir.clone();
        tokio::task::spawn_blocking(move || identity::prepare_workspace(&dir, user))
            .await
            .map_err(|e| e.to_string())?
    }
}

/// State of [`DockerToolSandbox::check_egress`] between checks.
#[derive(Default)]
struct EgressCheck {
    /// The last check could not set up the network: check again.
    setup_failed: bool,
    /// The setup failure was logged as an ERROR (once per process).
    setup_error_logged: bool,
    /// ID of the network the current decision was made for.
    network_id: Option<String>,
}

/// The engine reports that a network the container uses does not exist
/// (on create, or with Docker 29 on start).
fn is_missing_network(e: &bollard::errors::Error) -> bool {
    matches!(
        e,
        bollard::errors::Error::DockerResponseServerError { status_code: 404, message }
            if message.contains("network")
    )
}

/// Any failure to bring a session up means the execution environment is
/// unavailable for this run.
fn unavailable(err: SandboxError) -> SandboxError {
    match err {
        SandboxError::Other(msg) => {
            SandboxError::Unavailable(format!("cannot start tool sandbox: {msg}"))
        }
        e => e,
    }
}

#[async_trait]
impl ToolSandbox for DockerToolSandbox {
    async fn start(
        &self,
        agent: &AgentSpec,
        run_id: RunId,
        network: NetworkMode,
    ) -> Result<Box<dyn SandboxSession>, SandboxError> {
        if *self.shutdown.borrow() {
            return Err(SandboxError::Unavailable(
                "platform is shutting down".to_owned(),
            ));
        }
        // Fail closed: without a passing egress probe the sandbox gets no
        // network at all (gvisor-sandbox design D7).
        let mut probed_network = None;
        let network = match network {
            NetworkMode::Egress => match self.egress_decision().await {
                (EgressStatus::Available, Some(id)) => {
                    probed_network = Some(id);
                    NetworkMode::Egress
                }
                _ => {
                    tracing::debug!(agent = %agent.id, %run_id, "egress unavailable; starting the sandbox without network");
                    NetworkMode::None
                }
            },
            NetworkMode::None => NetworkMode::None,
        };
        let user = self.container_user().await.map_err(unavailable)?;
        let workspace = self
            .prepare_workspace_as(agent, user)
            .await
            .map_err(|msg| unavailable(SandboxError::Other(msg)))?;
        let user = user.user_spec();
        let name = spec::tool_container_name(&agent.id, run_id);
        let mut body =
            spec::tool_container_body(&self.config, agent, run_id, &workspace, &user, network);
        if network == NetworkMode::Egress && resolv::needed(&self.config) {
            let path = self.resolv_conf().await.map_err(unavailable)?;
            spec::mount_resolv_conf(&mut body, &path);
        }
        let options = CreateContainerOptionsBuilder::default().name(&name).build();
        // Armed before the create request: if this future is dropped while
        // the engine is still creating the container, it is removed by name
        // in the background (best effort; `LazySandbox` normally keeps the
        // start from being dropped and removes by name itself).
        let guard = RemoveOnDrop::new(self.docker.clone(), name.clone());
        if let Err(e) = self.docker.create_container(Some(options), body).await {
            guard.disarm();
            if network == NetworkMode::Egress && is_missing_network(&e) {
                self.egress_network_gone().await;
            }
            return Err(unavailable(map_err("create tool container", e)));
        }
        // From here on the container must be removed if anything fails.
        if let Err(e) = self.docker.start_container(&name, None).await {
            // Docker 29 reports a missing network when the container
            // starts, not when it is created.
            if network == NetworkMode::Egress && is_missing_network(&e) {
                self.egress_network_gone().await;
            }
            let err = unavailable(map_err("start tool container", e));
            let _ = remove_container(&self.docker, &name).await;
            guard.disarm();
            return Err(err);
        }
        // The network may have been replaced between the decision and the
        // create (the engine resolves the name then). Nothing of the agent
        // runs before the first exec, so checking now is in time.
        if let Some(probed) = &probed_network {
            let joined = self.joined_network_id(&name).await;
            if joined.as_deref() != Some(probed.as_str()) {
                tracing::warn!(container = %name, network = %self.config.network, "the egress network changed while the sandbox started; it is probed again");
                let _ = remove_container(&self.docker, &name).await;
                guard.disarm();
                self.egress_network_gone().await;
                return Err(SandboxError::Unavailable(
                    "cannot start tool sandbox: the egress network changed while it started"
                        .to_owned(),
                ));
            }
        }
        tracing::debug!(container = %name, agent = %agent.id, %run_id, ?network, "tool sandbox started");
        Ok(Box::new(DockerSession {
            docker: self.docker.clone(),
            name,
            user,
            sigkill_is_memory_limit: spec::is_gvisor(&self.config.runtime),
            shutdown: self.shutdown.subscribe(),
            oom_reported: AtomicBool::new(false),
            active_execs: AtomicUsize::new(0),
            restart: Mutex::new(Restart::default()),
            guard: Some(guard),
        }))
    }

    /// Removes this instance's containers of `run_id`, selected by the run-id
    /// label (container names carry a random suffix, so they cannot be
    /// rebuilt from the run id).
    async fn remove_run(&self, agent: &AgentSpec, run_id: RunId) -> Result<(), SandboxError> {
        let selector = run_selector(&self.config.instance, run_id);
        let n = remove_labelled(&self.docker, &selector, "run ended").await?;
        if n > 0 {
            tracing::debug!(agent = %agent.id, %run_id, removed = n, "removed leftover run container");
        }
        Ok(())
    }

    async fn remove_by_agent(
        &self,
        tenant: TenantId,
        key: AgentKey,
    ) -> Result<usize, SandboxError> {
        let selector = agent_selector(&self.config.instance, tenant, key);
        remove_labelled(&self.docker, &selector, "agent deleted").await
    }

    async fn remove_by_tenant(&self, tenant: TenantId) -> Result<usize, SandboxError> {
        let selector = tenant_selector(&self.config.instance, tenant);
        remove_labelled(&self.docker, &selector, "tenant deleted").await
    }

    async fn sweep_orphans(
        &self,
        is_active: &(dyn Fn(RunId) -> bool + Send + Sync),
        min_age: Duration,
    ) -> Result<usize, SandboxError> {
        sweep_orphans(&self.docker, &self.config.instance, is_active, min_age).await
    }

    async fn prepare_workspace(&self, agent: &AgentSpec) -> Result<(), SandboxError> {
        let user = self.container_user().await?;
        self.prepare_workspace_as(agent, user)
            .await
            .map(|_| ())
            .map_err(SandboxError::Other)
    }

    async fn health_check(&self) -> Result<(), SandboxError> {
        self.docker.ping().await.map_err(|e| {
            SandboxError::Unavailable(format!("cannot reach the container engine: {e}"))
        })?;
        match self.docker.inspect_image(&self.config.image).await {
            Ok(_) => Ok(()),
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => Err(SandboxError::Unavailable(format!(
                "tool image {} not found; build it (see images/tools/README.md)",
                self.config.image
            ))),
            Err(e) => Err(map_err("inspect tool image", e)),
        }
    }
}

impl EgressStatusSource for DockerToolSandbox {
    fn egress_status(&self) -> EgressStatus {
        DockerToolSandbox::egress_status(self)
    }
}

/// A running tool container. Dropping it without [`SandboxSession::stop`]
/// removes the container in the background (when inside a Tokio runtime);
/// otherwise [`DockerToolSandbox::cleanup_orphans`] removes it on the next
/// platform start, by its labels.
pub struct DockerSession {
    docker: Docker,
    name: String,
    user: String,
    /// gVisor: a container that ended through SIGKILL (exit code 137)
    /// without the platform stopping it was killed by the memory limit,
    /// even when the engine did not record `OOMKilled`, unless there is
    /// evidence that the agent killed the keep-alive process (see
    /// [`DockerSession::container_end`]).
    sigkill_is_memory_limit: bool,
    shutdown: watch::Receiver<bool>,
    /// Fallback OOM detection only (cgroup counter unreadable): the engine's
    /// `OOMKilled` flag is sticky for the container's lifetime, so only the
    /// first SIGKILL exit after it was set is attributed to OOM.
    oom_reported: AtomicBool,
    /// Number of user execs currently running in this session. When a
    /// timed-out exec is the only one, every exec root in the container
    /// belongs to it, so the kill does not depend on agent-writable state.
    active_execs: AtomicUsize,
    /// Whether the container ended and must be started again before the
    /// next exec (see [`DockerSession::ensure_running`]).
    restart: Mutex<Restart>,
    guard: Option<RemoveOnDrop>,
}

/// Restart bookkeeping of a session whose container ended.
#[derive(Debug, Default)]
struct Restart {
    /// The container is known to have ended; start it before the next exec.
    pending: bool,
    /// The ending was already reported to the agent (as a resource limit on
    /// the exec it happened in), so the restart needs no extra note.
    reported: bool,
}

/// The state of the container after an exec ended without a usable exit
/// code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContainerEnd {
    /// Still running: the exec itself ended.
    Running,
    /// Stopped, killed by the memory limit (`State.OOMKilled`, or under
    /// gVisor a SIGKILL exit of the container that the agent did not cause
    /// by killing the keep-alive process).
    OomKilled,
    /// Stopped for another reason, or its state is unknown.
    Stopped,
}

impl DockerSession {
    /// Whether the container is still running and, once it stopped,
    /// whether the memory limit killed it. Waits up to `wait` for the engine
    /// to notice a stop. Under gVisor the memory limit applies to the whole
    /// sandbox (sentry and application), so hitting it ends the container
    /// rather than one process; the engine then reports `OOMKilled`.
    ///
    /// `exec_survived`: the sandbox itself ended the processes of an exec of
    /// the agent and then took no further exec, i.e. the container's init
    /// ended inside a running sandbox. A sandbox the memory limit ends takes
    /// every exec with it (the runtime reports the lost process, the engine
    /// [`SANDBOX_LOST_EXIT`]), so a container that stopped with SIGKILL's
    /// exit code under such an exec was ended from inside (e.g.
    /// `kill -9 -1`, `kill -9 1`).
    async fn container_end(&self, wait: Duration, exec_survived: bool) -> ContainerEnd {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let state = self
                .docker
                .inspect_container(&self.name, None)
                .await
                .ok()
                .and_then(|c| c.state);
            match state {
                Some(s) if s.running == Some(true) => {
                    if tokio::time::Instant::now() >= deadline {
                        return ContainerEnd::Running;
                    }
                }
                // runc: the memory limit kills single processes and the
                // engine keeps `OOMKilled` set for the rest of the
                // container's life. Once an exec was told about that OOM
                // kill, the flag says nothing about why the container
                // stopped later (e.g. the agent ran `kill -9 -1`).
                Some(s)
                    if s.oom_killed == Some(true)
                        && !self.sigkill_is_memory_limit
                        && self.oom_reported.load(Ordering::SeqCst) =>
                {
                    return ContainerEnd::Stopped;
                }
                Some(s) if s.oom_killed == Some(true) => return ContainerEnd::OomKilled,
                // Under gVisor the host kernel kills the whole sandbox with
                // SIGKILL when it hits the memory limit. The engine learns
                // of the OOM from a separate event, which the runtime shim
                // can miss when the container's cgroup is removed right away
                // (seen on a loaded host: `OOMKilled` stays false while the
                // exit code is 137). Nothing else of the platform's kills a
                // running session's container. The only other source is the
                // agent itself killing its container's keep-alive process
                // (or init): that is recognised by the exec it happened in,
                // or by the init's log line when the keep-alive process was
                // killed. What remains (`kill -9 1` as the last thing an
                // exec does, or from a background process; a forged log
                // line) mislabels nothing but the agent's own run.
                Some(s) if self.sigkill_is_memory_limit && s.exit_code == Some(SIGKILL_EXIT) => {
                    if exec_survived || self.keep_alive_killed(s.started_at.as_deref()).await {
                        return ContainerEnd::Stopped;
                    }
                    return ContainerEnd::OomKilled;
                }
                _ => return ContainerEnd::Stopped,
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Whether the init logged that the keep-alive process was killed
    /// ([`KEEP_ALIVE_KILLED_LOG`]) since the container last started at
    /// `started_at`. `false` when the log cannot be read (e.g. a log driver
    /// without read support), which keeps the memory-limit reading.
    async fn keep_alive_killed(&self, started_at: Option<&str>) -> bool {
        let Some(start) = started_at.and_then(timestamp_key) else {
            return false;
        };
        // Both streams: the init writes to its stderr, but under gVisor the
        // engine records the line as stdout (runsc release-20261026.0).
        let options = LogsOptionsBuilder::new()
            .stdout(true)
            .stderr(true)
            .timestamps(true)
            .tail(KEEP_ALIVE_LOG_TAIL)
            .build();
        let read = async {
            let mut logs = self.docker.logs(&self.name, Some(options));
            let mut found = false;
            while let Some(item) = logs.next().await {
                let line = item?.into_bytes();
                found |= is_keep_alive_kill(&String::from_utf8_lossy(&line), start);
            }
            Ok::<_, bollard::errors::Error>(found)
        };
        match tokio::time::timeout(HELPER_TIMEOUT, read).await {
            Ok(Ok(found)) => found,
            Ok(Err(e)) => {
                tracing::warn!(container = %self.name, error = %e, "cannot read the container log");
                false
            }
            Err(_) => {
                tracing::warn!(container = %self.name, "reading the container log timed out");
                false
            }
        }
    }

    /// Start the container again if it ended. The workspace is a bind mount
    /// and survives; `/tmp` is a fresh tmpfs. Returns a note for the agent
    /// when the ending was not reported yet. Without `force_check` this
    /// costs nothing unless an earlier exec saw the container end.
    async fn ensure_running(
        &self,
        force_check: bool,
    ) -> Result<Option<&'static str>, SandboxError> {
        let mut restart = self.restart.lock().await;
        if !restart.pending && !force_check {
            return Ok(None);
        }
        let end = self.container_end(Duration::ZERO, false).await;
        if end == ContainerEnd::Running {
            *restart = Restart::default();
            return Ok(None);
        }
        tracing::info!(container = %self.name, ?end, "starting ended tool container again");
        match self.docker.start_container(&self.name, None).await {
            Ok(())
            | Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 304, ..
            }) => {}
            Err(e) => {
                return Err(SandboxError::Other(format!(
                    "the sandbox has stopped and cannot be started again: {e}"
                )));
            }
        }
        // The start resets the engine's `OOMKilled`; the fallback detection
        // starts over with the new container life.
        self.oom_reported.store(false, Ordering::SeqCst);
        let note = match (restart.reported, end) {
            (true, _) => None,
            (false, ContainerEnd::OomKilled) => Some(SANDBOX_ENDED_NOTE),
            (false, _) => Some(SANDBOX_RESTARTED_NOTE),
        };
        *restart = Restart::default();
        Ok(note)
    }

    /// Remember that the container ended; `reported` when the result of the
    /// exec it ended in already tells the agent.
    async fn mark_ended(&self, reported: bool) {
        *self.restart.lock().await = Restart {
            pending: true,
            reported,
        };
    }

    /// Name of the container (for logs and tests).
    pub fn container_name(&self) -> &str {
        &self.name
    }

    async fn oom_killed(&self) -> Option<bool> {
        self.docker
            .inspect_container(&self.name, None)
            .await
            .ok()
            .and_then(|c| c.state)
            .and_then(|s| s.oom_killed)
    }

    /// Exit code of a finished exec; `None` while it is still running.
    async fn exit_code(&self, exec_id: &str, wait: Duration) -> Result<Option<i64>, SandboxError> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let inspect = self
                .docker
                .inspect_exec(exec_id)
                .await
                .map_err(|e| map_err("inspect exec", e))?;
            if inspect.running != Some(true) {
                return Ok(inspect.exit_code);
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(None);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Run a platform helper script (`sh -c script sh marker`) in the
    /// container and return its stdout; `None` on failure (logged).
    async fn run_helper(&self, what: &str, script: &str, args: &[&str]) -> Option<String> {
        let cmd: Vec<&str> = ["sh", "-c", script, "sh"]
            .into_iter()
            .chain(args.iter().copied())
            .collect();
        let options = CreateExecOptions {
            cmd: Some(cmd),
            user: Some(self.user.as_str()),
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            ..Default::default()
        };
        let run = async {
            let exec = self.docker.create_exec(&self.name, options).await?;
            let mut stdout = Vec::new();
            if let StartExecResults::Attached { mut output, .. } =
                self.docker.start_exec(&exec.id, None).await?
            {
                while let Some(item) = output.next().await {
                    if let LogOutput::StdOut { message } = item? {
                        stdout.extend_from_slice(&message);
                    }
                }
            }
            Ok::<_, bollard::errors::Error>(String::from_utf8_lossy(&stdout).into_owned())
        };
        match tokio::time::timeout(HELPER_TIMEOUT, run).await {
            Ok(Ok(out)) => Some(out),
            Ok(Err(e)) => {
                tracing::warn!(container = %self.name, error = %e, "helper exec failed: {what}");
                None
            }
            Err(_) => {
                tracing::warn!(container = %self.name, "helper exec timed out: {what}");
                None
            }
        }
    }

    /// Whether the sandbox still starts a new exec (a no-op printing a
    /// token). `false` when the container is not running or the runtime
    /// cannot start a process in it, e.g. because its init has ended.
    async fn sandbox_alive(&self) -> bool {
        const TOKEN: &str = "agents-alive";
        let options = CreateExecOptions {
            cmd: Some(vec!["echo", TOKEN]),
            user: Some(self.user.as_str()),
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            ..Default::default()
        };
        let run = async {
            let exec = self.docker.create_exec(&self.name, options).await?;
            let mut stdout = Vec::new();
            if let StartExecResults::Attached { mut output, .. } =
                self.docker.start_exec(&exec.id, None).await?
            {
                while let Some(item) = output.next().await {
                    if let LogOutput::StdOut { message } = item? {
                        stdout.extend_from_slice(&message);
                    }
                }
            }
            Ok::<_, bollard::errors::Error>(stdout)
        };
        match tokio::time::timeout(HELPER_TIMEOUT, run).await {
            Ok(Ok(out)) => String::from_utf8_lossy(&out).trim() == TOKEN,
            Ok(Err(e)) => {
                tracing::debug!(container = %self.name, error = %e, "liveness exec failed");
                false
            }
            Err(_) => {
                tracing::debug!(container = %self.name, "liveness exec timed out");
                false
            }
        }
    }

    /// Kill every process of the exec tagged with `marker`, best effort.
    async fn kill_exec(&self, marker: &str, sole: bool) {
        let mode = if sole { "sole" } else { "shared" };
        self.run_helper("kill timed-out exec", KILL_SCRIPT, &[marker, mode])
            .await;
    }

    /// Whether the exec tagged with `marker`, which ended with SIGKILL, was
    /// OOM-killed. Primary source: the container cgroup's `oom_kill` counter
    /// compared with its value when the exec started. Fallback (counter
    /// unreadable): the engine's sticky `OOMKilled` flag, attributed only to
    /// the first SIGKILL exit after it was set. The second value: whether
    /// the counter could be read.
    async fn exec_oom_killed(&self, marker: &str) -> (Option<bool>, bool) {
        let mut counter_known = false;
        // The counter is bumped before the victim receives SIGKILL; re-check
        // once in case the exec ended through a killed child first.
        for attempt in 0..2 {
            if attempt > 0 {
                tokio::time::sleep(OOM_RECHECK_DELAY).await;
            }
            let out = self
                .run_helper("OOM check", OOM_CHECK_SCRIPT, &[marker])
                .await;
            match out.as_deref().and_then(parse_oom_check) {
                Some(true) => {
                    // The engine's sticky `OOMKilled` now stands for this
                    // OOM kill; the fallback must not attribute it again
                    // (e.g. to a later exec that ends with SIGKILL in a
                    // container the agent stopped with `kill -9 -1`).
                    self.oom_reported.store(true, Ordering::SeqCst);
                    return (Some(true), true);
                }
                Some(false) => counter_known = true,
                None => break,
            }
        }
        if counter_known {
            return (Some(false), true);
        }
        if self.oom_reported.load(Ordering::SeqCst) {
            return (None, false);
        }
        // The engine may record `OOMKilled` slightly later; re-check briefly.
        for attempt in 0..=OOM_RECHECKS {
            if attempt > 0 {
                tokio::time::sleep(OOM_RECHECK_DELAY).await;
            }
            if self.oom_killed().await == Some(true) {
                return (Some(!self.oom_reported.swap(true, Ordering::SeqCst)), false);
            }
        }
        (None, false)
    }
}

/// Decrements the session's running-exec count when an exec ends.
struct ActiveExec<'a>(&'a AtomicUsize);

impl Drop for ActiveExec<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl SandboxSession for DockerSession {
    async fn exec(
        &self,
        cmd: ExecRequest,
        timeout: Duration,
    ) -> Result<ToolExecOutput, SandboxError> {
        if *self.shutdown.borrow() {
            return Ok(ToolExecOutput {
                exit_code: None,
                stdout: Vec::new(),
                stderr: Vec::new(),
                termination: Termination::Cancelled,
                truncated: false,
            });
        }
        if cmd.argv.is_empty() {
            return Err(SandboxError::Other("exec: empty command".to_owned()));
        }
        let marker = uuid::Uuid::new_v4().simple().to_string();
        let env: Vec<String> = cmd
            .env
            .iter()
            .filter(|(k, _)| k != EXEC_MARKER_ENV)
            .map(|(k, v)| format!("{k}={v}"))
            .chain(std::iter::once(format!("{EXEC_MARKER_ENV}={marker}")))
            .collect();
        let argv: Vec<&str> = ["sh", "-c", EXEC_WRAPPER, "sh"]
            .into_iter()
            .chain(cmd.argv.iter().map(String::as_str))
            .collect();
        let options = CreateExecOptions {
            cmd: Some(argv),
            env: Some(env.iter().map(String::as_str).collect()),
            working_dir: Some(cmd.workdir()),
            user: Some(self.user.as_str()),
            attach_stdin: Some(cmd.stdin.is_some()),
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            tty: Some(false),
            ..Default::default()
        };
        self.active_execs.fetch_add(1, Ordering::SeqCst);
        let _active = ActiveExec(&self.active_execs);
        let mut note = self.ensure_running(false).await?;
        // The container is not running (409), e.g. a background process made
        // the gVisor sandbox hit its memory limit after the last exec, or the
        // memory limit killed its init (runc) and the engine still saw it
        // running when the exec was created: start it again and retry once.
        let mut retried = false;
        let (exec, started) = loop {
            let created = match self.docker.create_exec(&self.name, options.clone()).await {
                Ok(exec) => self
                    .docker
                    .start_exec(
                        &exec.id,
                        Some(StartExecOptions {
                            detach: false,
                            tty: false,
                            output_capacity: None,
                        }),
                    )
                    .await
                    .map(|started| (exec, started))
                    .map_err(|e| ("start exec", e)),
                Err(e) => Err(("create exec", e)),
            };
            match created {
                Ok(ok) => break ok,
                Err((
                    _,
                    bollard::errors::Error::DockerResponseServerError {
                        status_code: 409, ..
                    },
                )) if !retried => {
                    retried = true;
                    note = self.ensure_running(true).await?.or(note);
                }
                Err((context, e)) => return Err(map_err(context, e)),
            }
        };
        let StartExecResults::Attached { output, mut input } = started else {
            return Err(SandboxError::Other("exec started detached".to_owned()));
        };

        let stdin = cmd.stdin;
        let stdin_task = tokio::spawn(async move {
            if let Some(data) = stdin {
                // Errors mean the process exited without reading all input.
                let _ = input.write_all(&data).await;
            }
            // Half-closing the connection closes the process's stdin.
            let _ = input.shutdown().await;
        });

        let mut collect = pin!(collect_capped(output, cmd.max_output_bytes));
        let mut shutdown = self.shutdown.clone();
        let (termination, collected) = tokio::select! {
            out = &mut collect => (Termination::Exited, Some(out)),
            _ = tokio::time::sleep(timeout) => (Termination::TimedOut, None),
            _ = shutdown.wait_for(|stop| *stop) => (Termination::Cancelled, None),
        };
        let captured = match collected {
            Some(out) => out,
            None => {
                tracing::info!(container = %self.name, ?termination, "killing exec");
                let sole = self.active_execs.load(Ordering::SeqCst) == 1;
                self.kill_exec(&marker, sole).await;
                // Keep what was produced before the kill. If the process
                // tree could not be killed, the stream never ends; give up.
                tokio::time::timeout(EXEC_DRAIN_TIMEOUT, &mut collect)
                    .await
                    .unwrap_or_default()
            }
        };
        stdin_task.abort();

        let wait = if termination == Termination::Exited {
            EXIT_CODE_WAIT
        } else {
            Duration::ZERO
        };
        let exit_code = match self.exit_code(&exec.id, wait).await {
            Ok(code) => code,
            // The exec may be gone with its container; decided below.
            Err(e) if termination == Termination::Exited => {
                tracing::debug!(container = %self.name, error = %e, "cannot inspect exec");
                None
            }
            Err(e) => return Err(e),
        };
        let mut stderr = captured.stderr;
        if let Some(note) = note {
            stderr = [note.as_bytes(), b"\n", &stderr].concat();
        }

        // No usable exit code: the container itself may have ended under the
        // exec (gVisor ends the whole sandbox when it hits its memory limit).
        // The next exec starts it again (`ensure_running`).
        if termination == Termination::Exited && matches!(exit_code, None | Some(SANDBOX_LOST_EXIT))
        {
            // gVisor: without the runtime's report of a lost process, the
            // sandbox ended the exec's processes itself, which it does when
            // the container's init ends (the agent killed it, `kill -9 1`).
            // The engine forgets the exec's exit code when it cleans up the
            // stopped container, so a loaded host can see no exit code here.
            let survived = self.sigkill_is_memory_limit
                && exit_code.is_none()
                && !runtime_lost_process(&captured.stderr_tail);
            match self.container_end(CONTAINER_END_WAIT, survived).await {
                ContainerEnd::Running => {}
                ContainerEnd::Stopped if survived => {
                    self.mark_ended(true).await;
                    return Ok(ToolExecOutput {
                        exit_code: Some(SIGKILL_EXIT),
                        stdout: captured.stdout,
                        stderr: with_note(&stderr, SANDBOX_STOPPED_NOTE),
                        termination: Termination::Exited,
                        truncated: captured.truncated,
                    });
                }
                ContainerEnd::OomKilled => {
                    self.mark_ended(true).await;
                    return Ok(ToolExecOutput {
                        exit_code: Some(SIGKILL_EXIT),
                        stdout: captured.stdout,
                        stderr: sandbox_ended_stderr(&stderr),
                        termination: Termination::ResourceLimit,
                        truncated: captured.truncated,
                    });
                }
                ContainerEnd::Stopped => {
                    self.mark_ended(false).await;
                    return Err(SandboxError::Other(
                        "the sandbox stopped while the command was running; it is started \
                         again for the next command"
                            .to_owned(),
                    ));
                }
            }
        }

        // gVisor: an exec killed inside a sandbox that survived it. When the
        // agent kills the container's init (or the keep-alive process, so
        // that the init exits), gVisor kills every process of the container,
        // this exec included, and the sandbox takes no further exec: then a
        // stop of the container is the agent's doing, not a memory limit.
        // When the sandbox still takes an exec, the SIGKILL was the
        // command's own (e.g. `timeout -s KILL`, `kill -9 $$`), and a stop
        // right after it is judged on its own (the init's log line; else
        // the memory limit with its OOM event missed).
        if self.sigkill_is_memory_limit
            && termination == Termination::Exited
            && exit_code == Some(SIGKILL_EXIT)
        {
            let ended_with_exec = !self.sandbox_alive().await;
            match self
                .container_end(KEEP_ALIVE_END_WAIT, ended_with_exec)
                .await
            {
                ContainerEnd::Running => {}
                ContainerEnd::OomKilled => {
                    self.mark_ended(true).await;
                    return Ok(ToolExecOutput {
                        exit_code: Some(SIGKILL_EXIT),
                        stdout: captured.stdout,
                        stderr: sandbox_ended_stderr(&stderr),
                        termination: Termination::ResourceLimit,
                        truncated: captured.truncated,
                    });
                }
                ContainerEnd::Stopped => {
                    self.mark_ended(true).await;
                    return Ok(ToolExecOutput {
                        exit_code,
                        stdout: captured.stdout,
                        stderr: with_note(&stderr, SANDBOX_STOPPED_NOTE),
                        termination: Termination::Exited,
                        truncated: captured.truncated,
                    });
                }
            }
        }

        // The kernel's OOM kill shows up as SIGKILL.
        let oom = if termination == Termination::Exited && exit_code == Some(SIGKILL_EXIT) {
            let (oom, counter_read) = self.exec_oom_killed(&marker).await;
            // runc: the counter cannot be read when the container is
            // stopping (its init died: the agent killed the keep-alive
            // process, or the memory limit killed it), and the exec's
            // processes were killed with it. The engine may still report it
            // running for a moment; wait for the stop so that the next exec
            // starts it again instead of racing it.
            if !counter_read
                && !self.sigkill_is_memory_limit
                && self.container_end(KEEP_ALIVE_END_WAIT, false).await != ContainerEnd::Running
            {
                self.mark_ended(false).await;
            }
            oom
        } else {
            None
        };
        Ok(ToolExecOutput {
            exit_code,
            stdout: captured.stdout,
            stderr,
            termination: classify_exit(termination, oom),
            truncated: captured.truncated,
        })
    }

    async fn stop(mut self: Box<Self>) -> Result<(), SandboxError> {
        let result = remove_container(&self.docker, &self.name).await;
        if result.is_ok()
            && let Some(guard) = self.guard.take()
        {
            guard.disarm();
        }
        // On failure the guard stays armed and retries in the background.
        result
    }
}

/// `stderr` with `note` on a line of its own at the end.
fn with_note(stderr: &[u8], note: &str) -> Vec<u8> {
    let mut out = stderr.to_vec();
    if !out.is_empty() && !out.ends_with(b"\n") {
        out.push(b'\n');
    }
    out.extend_from_slice(note.as_bytes());
    out.push(b'\n');
    out
}

/// Stderr of an exec whose sandbox ended under it: the runtime's own
/// complaint about the lost process (gVisor: `waiting on pid ...: urpc
/// method "containerManager.WaitPID" failed`) is dropped and
/// [`SANDBOX_ENDED_NOTE`] appended.
fn sandbox_ended_stderr(stderr: &[u8]) -> Vec<u8> {
    let mut out: Vec<u8> = stderr
        .split_inclusive(|&b| b == b'\n')
        .filter(|line| {
            let line = String::from_utf8_lossy(line);
            !(line.starts_with("waiting on pid ") && line.contains("urpc method"))
        })
        .flatten()
        .copied()
        .collect();
    if !out.is_empty() && !out.ends_with(b"\n") {
        out.push(b'\n');
    }
    out.extend_from_slice(SANDBOX_ENDED_NOTE.as_bytes());
    out.push(b'\n');
    out
}

/// Output of one exec, capped at a total size.
#[derive(Debug, Default)]
struct Captured {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    truncated: bool,
    /// The last [`STDERR_TAIL`] bytes of stderr, also beyond the cap: the
    /// runtime reports a lost sandbox there, after the command's output.
    stderr_tail: Vec<u8>,
}

/// Size of [`Captured::stderr_tail`].
const STDERR_TAIL: usize = 1024;

/// Whether the runtime reported that it lost the exec's process with its
/// sandbox (gVisor: `waiting on pid ...: urpc method
/// "containerManager.WaitPID" failed`), i.e. the sandbox ended abruptly
/// under the exec (the memory limit) instead of ending its processes itself
/// (the agent killed its init).
fn runtime_lost_process(stderr_tail: &[u8]) -> bool {
    String::from_utf8_lossy(stderr_tail)
        .lines()
        .any(|l| l.contains("waiting on pid ") && l.contains("urpc method"))
}

/// Read the exec's output stream until it ends, keeping at most `max` bytes
/// of stdout and stderr combined. Output beyond that is read and discarded
/// (so the process is not blocked on a full pipe) and flagged.
async fn collect_capped<S>(mut output: S, max: usize) -> Captured
where
    S: Stream<Item = Result<LogOutput, bollard::errors::Error>> + Unpin,
{
    let mut c = Captured::default();
    while let Some(item) = output.next().await {
        let message = match item {
            Ok(LogOutput::StdOut { message }) => (false, message),
            Ok(LogOutput::StdErr { message }) => (true, message),
            Ok(_) => continue,
            Err(e) => {
                tracing::debug!(error = %e, "exec stream ended with error");
                break;
            }
        };
        let (is_err, message) = message;
        if is_err {
            let keep = &message[message.len().saturating_sub(STDERR_TAIL)..];
            c.stderr_tail.extend_from_slice(keep);
            let excess = c.stderr_tail.len().saturating_sub(STDERR_TAIL);
            c.stderr_tail.drain(..excess);
        }
        let room = max.saturating_sub(c.stdout.len() + c.stderr.len());
        if message.len() > room {
            c.truncated = true;
        }
        let buf = if is_err { &mut c.stderr } else { &mut c.stdout };
        buf.extend_from_slice(&message[..message.len().min(room)]);
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    fn out(s: &str) -> Result<LogOutput, bollard::errors::Error> {
        Ok(LogOutput::StdOut {
            message: Bytes::from(s.to_owned()),
        })
    }

    fn err(s: &str) -> Result<LogOutput, bollard::errors::Error> {
        Ok(LogOutput::StdErr {
            message: Bytes::from(s.to_owned()),
        })
    }

    #[tokio::test]
    async fn caps_combined_output_and_flags_truncation() {
        let stream = futures::stream::iter(vec![out("abcd"), err("efgh"), out("ijkl")]);
        let c = collect_capped(stream, 6).await;
        assert_eq!(c.stdout, b"abcd");
        assert_eq!(c.stderr, b"ef");
        assert!(c.truncated);

        let stream = futures::stream::iter(vec![out("ab"), err("cd")]);
        let c = collect_capped(stream, 4).await;
        assert_eq!(
            (c.stdout.as_slice(), c.stderr.as_slice()),
            (&b"ab"[..], &b"cd"[..])
        );
        assert!(!c.truncated);
    }

    #[tokio::test]
    async fn runtime_report_of_a_lost_process_is_seen_beyond_the_cap() {
        let lost = "waiting on pid 3: waiting on PID 3 in sandbox \"x\": urpc method \
                    \"containerManager.WaitPID\" failed: EOF\n";
        let noise = "y".repeat(5000);
        let stream = futures::stream::iter(vec![err(&noise), out("z"), err(lost)]);
        let c = collect_capped(stream, 100).await;
        assert!(c.truncated);
        assert_eq!(c.stderr.len(), 100);
        assert!(c.stderr_tail.len() <= STDERR_TAIL);
        assert!(runtime_lost_process(&c.stderr_tail));

        let stream = futures::stream::iter(vec![err("killed\n"), out(lost)]);
        let c = collect_capped(stream, 100).await;
        assert!(
            !runtime_lost_process(&c.stderr_tail),
            "stdout does not count"
        );
    }

    #[test]
    fn docker_timestamps_order_like_time() {
        let key = |s| timestamp_key(s).unwrap();
        assert_eq!(
            key("2026-11-02T14:05:21.2034863Z"),
            ("2026-11-02T14:05:21", 203_486_300)
        );
        assert_eq!(key("2026-11-02T14:05:21Z"), ("2026-11-02T14:05:21", 0));
        // Docker trims trailing zeros in `State.StartedAt`, not in log lines.
        assert!(key("2026-11-02T14:05:21.5Z") > key("2026-11-02T14:05:21.203486330Z"));
        assert!(key("2026-11-02T14:05:22.0001Z") > key("2026-11-02T14:05:21.999999999Z"));
        for bad in [
            "",
            "2026-11-02T14:05:21",
            "2026-11-02T14:05:21+08:00",
            "2026-11-02 14:05:21Z",
            "2026-11-02T14:05:21.1234567890Z",
            "2026-11-02T14:05:21.x1Z",
            "0001-01-01T00:00:00Z junk",
        ] {
            assert_eq!(timestamp_key(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn keep_alive_kill_counts_only_in_the_current_container_life() {
        let start = timestamp_key("2026-11-02T14:05:21.67Z").unwrap();
        let line = |ts: &str| {
            format!("{ts} [INFO  tini (1)] Main child exited with signal (with signal 'Killed')\n")
        };
        assert!(is_keep_alive_kill(
            &line("2026-11-02T14:05:31.000000001Z"),
            start
        ));
        assert!(is_keep_alive_kill(
            &line("2026-11-02T14:05:21.670000000Z"),
            start
        ));
        // An earlier life of the same container.
        assert!(!is_keep_alive_kill(
            &line("2026-11-02T14:05:21.203519529Z"),
            start
        ));
        assert!(!is_keep_alive_kill(
            "2026-11-02T14:05:31.0Z [INFO  tini (1)] Spawned child process 'sleep' with pid '2'\n",
            start
        ));
        assert!(!is_keep_alive_kill(
            "2026-11-02T14:05:31.0Z [INFO  tini (1)] Main child exited normally (with status '0')\n",
            start
        ));
        assert!(!is_keep_alive_kill("no timestamp", start));
    }

    #[test]
    fn stopped_note_goes_on_its_own_line() {
        let out = with_note(b"partial", SANDBOX_STOPPED_NOTE);
        assert!(out.starts_with(b"partial\n[sandbox] "));
        assert!(out.ends_with(b"\n"));
        assert!(!String::from_utf8_lossy(&out).contains("memory limit"));
        assert_eq!(with_note(b"", "n"), b"n\n");
    }

    #[test]
    fn oom_check_compares_counter_with_exec_start() {
        assert_eq!(parse_oom_check("0 1\n"), Some(true));
        assert_eq!(parse_oom_check("2 2\n"), Some(false));
        assert_eq!(parse_oom_check("- 3\n"), None);
        assert_eq!(parse_oom_check("1 -\n"), None);
        assert_eq!(parse_oom_check(""), None);
    }

    #[test]
    fn ended_sandbox_stderr_drops_runtime_noise_and_explains() {
        let raw = b"partial\nwaiting on pid 3: waiting on PID 3 in sandbox \"abc\": \
urpc method \"containerManager.WaitPID\" failed: EOF\n";
        let out = String::from_utf8(sandbox_ended_stderr(raw)).unwrap();
        assert_eq!(out, format!("partial\n{SANDBOX_ENDED_NOTE}\n"));
        let out = String::from_utf8(sandbox_ended_stderr(b"no newline")).unwrap();
        assert_eq!(out, format!("no newline\n{SANDBOX_ENDED_NOTE}\n"));
        let out = String::from_utf8(sandbox_ended_stderr(b"")).unwrap();
        assert_eq!(out, format!("{SANDBOX_ENDED_NOTE}\n"));
        // Other lines that merely mention the runtime are kept.
        let out = String::from_utf8(sandbox_ended_stderr(b"urpc method x\n")).unwrap();
        assert!(out.starts_with("urpc method x\n"));
    }

    #[test]
    fn start_failures_are_unavailable() {
        assert!(matches!(
            unavailable(SandboxError::Other("boom".into())),
            SandboxError::Unavailable(m) if m.contains("boom")
        ));
    }
}
