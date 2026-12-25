//! Sandbox configuration.

use std::path::PathBuf;
use std::time::Duration;

/// Default name of the platform's bridge network.
pub const DEFAULT_NETWORK: &str = "agents-net";
/// Default for [`SandboxConfig::user`]: the non-root `uid:gid` containers
/// run as when the platform itself runs as root.
pub const DEFAULT_USER: &str = "1000:1000";
/// Default container runtime: gVisor (gvisor-sandbox design D1).
pub const DEFAULT_RUNTIME: &str = "runsc";
/// Environment variable test harnesses read to pick the runtime of the real
/// Docker sandboxes they start (see [`test_runtime`]).
pub const TEST_RUNTIME_ENV: &str = "AGENTS_TEST_RUNTIME";

/// Runtime for test harnesses that start a real [`crate::DockerToolSandbox`]:
/// the value of `AGENTS_TEST_RUNTIME` when set and not empty, otherwise
/// `runc`, so development engines without gVisor (macOS / OrbStack) keep
/// working. `scripts/test-linux.sh` sets it to `runsc` in the Lima VM.
pub fn test_runtime() -> String {
    std::env::var(TEST_RUNTIME_ENV)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "runc".to_owned())
}

/// Settings for [`crate::DockerSandbox`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxConfig {
    /// Tool image reference, e.g. `agents-tools:0.1.0`.
    pub image: String,
    /// Name of the bridge network run containers are attached to.
    pub network: String,
    /// Platform data directory; per-run files live under `<data_dir>/runs`.
    pub data_dir: PathBuf,
    /// Time between SIGTERM and SIGKILL when a run is stopped.
    pub stop_grace: Duration,
    /// Container runtime registered in the engine (`runsc` for gVisor,
    /// `runc` only where gVisor is unavailable). Set on every run container.
    pub runtime: String,
    /// Numeric `uid:gid` the container process runs as **only when the
    /// platform runs as root**; the workspace is then `chown`ed to it. It
    /// must not be root. Otherwise containers run as the platform's own
    /// uid:gid, which owns the (mode `0700`) workspace (gvisor-sandbox D3).
    /// See [`crate::DockerToolSandbox::container_user`].
    pub user: String,
    /// Identifies this platform instance in container labels, so that
    /// [`crate::DockerToolSandbox::cleanup_orphans`] only removes containers it
    /// owns when several instances share one engine.
    pub instance: String,
    /// Per-stream cap on captured stdout / stderr; further output is dropped.
    pub max_output_bytes: usize,
    /// DNS servers of egress sandboxes (a resolver file mounted read-only
    /// over `/etc/resolv.conf`). Empty: under
    /// runc Docker's embedded resolver, under gVisor the host's resolvers.
    pub dns: Vec<std::net::IpAddr>,
    /// Port of the platform's web listener (`[server] listen`). The egress
    /// probe tries the host on it (see [`crate::egress`]).
    pub platform_port: u16,
    /// Extra addresses the egress probe tries (`[sandbox]
    /// egress_probe_targets`).
    pub egress_probe_targets: Vec<std::net::SocketAddr>,
}

/// Port of `[server] listen` (`host:port`); 8080 when it has none.
pub(crate) fn listen_port(listen: &str) -> u16 {
    listen
        .rsplit_once(':')
        .and_then(|(_, port)| port.parse().ok())
        .unwrap_or(8080)
}

impl SandboxConfig {
    pub fn new(image: impl Into<String>, data_dir: impl Into<PathBuf>) -> Self {
        Self {
            image: image.into(),
            network: DEFAULT_NETWORK.to_owned(),
            data_dir: data_dir.into(),
            stop_grace: Duration::from_secs(10),
            runtime: DEFAULT_RUNTIME.to_owned(),
            user: DEFAULT_USER.to_owned(),
            instance: "default".to_owned(),
            max_output_bytes: 32 * 1024 * 1024,
            dns: Vec::new(),
            platform_port: 8080,
            egress_probe_targets: Vec::new(),
        }
    }

    /// Build from the platform configuration file.
    pub fn from_platform(config: &agents_core::config::Config) -> Self {
        Self {
            runtime: config.sandbox.runtime.as_str().to_owned(),
            user: config.sandbox.container_user.clone(),
            dns: config.sandbox.dns.clone(),
            platform_port: listen_port(&config.server.listen),
            egress_probe_targets: config.sandbox.egress_probe_targets.clone(),
            ..Self::new(config.runtime_image.image.clone(), config.data_dir.clone())
        }
    }

    /// Host directory holding the files materialised for one run.
    pub fn run_dir(&self, run_id: agents_core::RunId) -> PathBuf {
        self.data_dir.join("runs").join(run_id.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLATFORM: &str = r#"
data_dir = "/var/lib/agents"
public_url = "https://agents.example.com"

[runtime_image]
image = "agents-tools:0.1.0"

[model_provider]
kind = "anthropic"
model = "claude-opus-5-5"
[model_provider.price]
input_per_mtok_micros = 4000000
output_per_mtok_micros = 20000000
cache_write_per_mtok_micros = 5000000
cache_read_per_mtok_micros = 200000
"#;

    #[test]
    fn from_platform_takes_the_configured_runtime() {
        let cfg = agents_core::config::Config::parse(PLATFORM).unwrap();
        let sc = SandboxConfig::from_platform(&cfg);
        assert_eq!(sc.runtime, "runsc");
        assert_eq!(sc.image, "agents-tools:0.1.0");
        assert_eq!(sc.data_dir, PathBuf::from("/var/lib/agents"));

        let cfg = agents_core::config::Config::parse(&format!(
            "{PLATFORM}\n[sandbox]\nruntime = \"runc\"\n"
        ))
        .unwrap();
        assert_eq!(SandboxConfig::from_platform(&cfg).runtime, "runc");
    }

    #[test]
    fn from_platform_takes_container_user_and_dns() {
        let cfg = agents_core::config::Config::parse(PLATFORM).unwrap();
        let sc = SandboxConfig::from_platform(&cfg);
        assert_eq!(sc.user, DEFAULT_USER);
        assert!(sc.dns.is_empty());

        let cfg = agents_core::config::Config::parse(&format!(
            "{PLATFORM}\n[sandbox]\ncontainer_user = \"2001:2002\"\ndns = [\"9.9.9.9\"]\n"
        ))
        .unwrap();
        let sc = SandboxConfig::from_platform(&cfg);
        assert_eq!(sc.user, "2001:2002");
        assert_eq!(sc.dns, vec!["9.9.9.9".parse::<std::net::IpAddr>().unwrap()]);
    }

    #[test]
    fn platform_port_comes_from_the_listen_address() {
        assert_eq!(listen_port("127.0.0.1:8080"), 8080);
        assert_eq!(listen_port("0.0.0.0:9000"), 9000);
        assert_eq!(listen_port("[::]:7000"), 7000);
        assert_eq!(listen_port("nonsense"), 8080);
        let cfg = agents_core::config::Config::parse(&format!(
            "{PLATFORM}\n[server]\nlisten = \"0.0.0.0:9123\"\n\n[sandbox]\negress_probe_targets = [\"10.1.2.3:22\"]\n"
        ))
        .unwrap();
        let sc = SandboxConfig::from_platform(&cfg);
        assert_eq!(sc.platform_port, 9123);
        assert_eq!(
            sc.egress_probe_targets,
            vec!["10.1.2.3:22".parse().unwrap()]
        );
    }

    #[test]
    fn library_default_is_gvisor() {
        assert_eq!(SandboxConfig::new("img", "/d").runtime, DEFAULT_RUNTIME);
        assert_eq!(DEFAULT_RUNTIME, "runsc");
    }
}
