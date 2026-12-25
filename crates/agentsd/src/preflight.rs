//! `agentsd preflight`: the startup checks of `agentsd run` on a given data
//! directory, without side effects (prod-to-vps D3).
//!
//! Checks, in order, each reported as one line on stdout:
//!
//! 1. `config`: the configuration file and the environment
//!    ([`app::check_config`]), with `data_dir` replaced by `--data-dir`;
//! 2. `model credentials`: the platform model provider
//!    ([`app::check_model_credentials`]);
//! 3. `data_dir`: `--data-dir` must exist (it is never created);
//! 4. `database`: open `<data-dir>/agents.db` and apply pending migrations
//!    ([`app::open_store`]);
//! 5. `decrypt <table>`: every value encrypted with the master key decrypts
//!    ([`agents_store::Store::check_encrypted_values`]); only counts are
//!    printed;
//! 6. `google connectors`: the `[google]` settings ([`GoogleConnectors`]);
//!    nothing is sent to Google;
//! 7. `container engine`, `sandbox runtime`, `tool image`, `tool container
//!    user`: [`app::sandbox_runtime_status`] and [`app::check_sandbox_ready`].
//!
//! The last line is `preflight: OK` or `preflight: FAILED (<n> checks
//! failed)`; the process exits 0 only after `OK`.
//!
//! Never done (unlike `run`): removing leftover containers, the egress
//! network and its probe container, the orphan sweep and other periodic
//! tasks, Discord (tenant bots and the shared bot), LINE, Google, the
//! scheduler, the proposal cards and the `tenant_events` poller. Files are
//! only written inside `--data-dir` (the database, its WAL files and the
//! container user's probe file, removed again).
//!
//! With `--serve <loopback addr>` and all checks passed, the web console and
//! API are served on that address until SIGTERM / SIGINT. What is off there:
//! no bot connects (every bot shows as not connected and messages cannot be
//! sent), no LINE webhook and no LINE view, no Google services tab and no
//! Drive / Calendar routes, no image generation, no runs (no model provider
//! is wired: a run cannot resolve a model; tool containers are unavailable),
//! and the scheduler does not run. Console actions still write to the
//! database in `--data-dir`, and the assembly finishes interrupted
//! workspace deletions and marks interrupted runs there, as `run` would;
//! sign-in still uses Discord / LINE Login when the operator signs in.

use std::fmt::Display;
use std::future::Future;
use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use agents_agent_loop::PlatformResolver;
use agents_core::config::{Config, Secrets};
use agents_core::sandbox::{EgressStatusSource, FixedEgressStatus};
use agents_model::ProviderSet;
use agents_sandbox::{DockerToolSandbox, SandboxConfig};
use agents_scheduler::SystemClock;
use agents_store::{MasterKey, Store};
use agents_web::PublicRouter;
use agents_web::console::StoreBotStatus;
use tokio::sync::watch;

use crate::app::{self, AssemblyDeps, GoogleConnectors, RuntimeStatus, UnavailableSandbox};
use crate::events::TenantEventHub;

/// `agentsd preflight` arguments.
#[derive(Debug, Clone)]
pub struct PreflightArgs {
    /// The configuration file (`--config`).
    pub config: PathBuf,
    /// Replaces the configuration's `data_dir`; must exist.
    pub data_dir: PathBuf,
    /// Serve the console and API here after the checks (loopback only).
    pub serve: Option<SocketAddr>,
}

/// Parses `--serve`: an IP address and port (`127.0.0.1:8082`,
/// `[::1]:8082`); only loopback addresses are accepted. Port 0 picks a free
/// port (the `serving:` line shows it).
pub fn parse_serve_addr(raw: &str) -> Result<SocketAddr, String> {
    let addr: SocketAddr = raw.trim().parse().map_err(|_| {
        format!("`{raw}` is not an address with a port, e.g. 127.0.0.1:8082 or [::1]:8082")
    })?;
    if !addr.ip().is_loopback() {
        return Err(format!(
            "`{raw}` is not a loopback address: preflight only serves on 127.0.0.0/8 or ::1"
        ));
    }
    Ok(addr)
}

/// Prints the report lines and counts the failed checks.
struct Report<'a> {
    out: &'a mut dyn Write,
    failed: usize,
}

impl Report<'_> {
    fn line(&mut self, line: impl Display) {
        // A closed stdout must not turn into a panic; the exit code still
        // tells the result.
        let _ = writeln!(self.out, "{line}");
        let _ = self.out.flush();
    }

    fn ok(&mut self, check: &str, detail: impl Display) {
        let detail = detail.to_string();
        if detail.is_empty() {
            self.line(format_args!("{check}: ok"));
        } else {
            self.line(format_args!("{check}: ok ({detail})"));
        }
    }

    fn fail(&mut self, check: &str, reason: impl Display) {
        self.failed += 1;
        self.line(format_args!("{check}: FAILED: {reason}"));
    }

    /// The final line; whether every check passed.
    fn finish(&mut self) -> bool {
        if self.failed == 0 {
            self.line("preflight: OK");
            true
        } else {
            let n = self.failed;
            let s = if n == 1 { "" } else { "s" };
            self.line(format_args!("preflight: FAILED ({n} check{s} failed)"));
            false
        }
    }
}

/// What the checks hand to `--serve`.
struct Checked {
    config: Config,
    secrets: Secrets,
    store: Store,
    key: MasterKey,
}

/// Runs the checks, prints the report to `out` and, with `--serve` and all
/// checks passed, serves until `shutdown` resolves. Returns whether every
/// check passed (and serving, if asked, worked).
pub async fn preflight(
    args: &PreflightArgs,
    out: &mut dyn Write,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> bool {
    let mut report = Report { out, failed: 0 };
    let checked = run_checks(args, &mut report).await;
    if !report.finish() {
        return false;
    }
    let (Some(addr), Some(checked)) = (args.serve, checked) else {
        return true;
    };
    match serve(checked, addr, &mut report, shutdown).await {
        Ok(()) => {
            report.line("preflight: stopped");
            true
        }
        Err(e) => {
            report.fail("serve", format_args!("{e:#}"));
            false
        }
    }
}

async fn run_checks(args: &PreflightArgs, report: &mut Report<'_>) -> Option<Checked> {
    let data_dir = match std::path::absolute(&args.data_dir) {
        Ok(dir) => dir,
        Err(e) => {
            report.fail("data_dir", format_args!("{}: {e}", args.data_dir.display()));
            return None;
        }
    };
    report.line(format_args!(
        "preflight: config {}, data_dir {}",
        args.config.display(),
        data_dir.display()
    ));

    // 1. Configuration and environment.
    let mut config = match Config::load(&args.config) {
        Ok(config) => config,
        Err(e) => {
            report.fail("config", format_args!("{e:#}"));
            return None;
        }
    };
    config.data_dir = data_dir.clone();
    if config.testing.cli_sessions {
        report.line(
            "preflight: note: [testing] cli_sessions is on (test-account console sessions); \
             never enable it in production",
        );
    }
    let secrets = match app::check_config(&config).await {
        Ok(secrets) => secrets,
        Err(e) => {
            report.fail("config", format_args!("{e:#}"));
            return None;
        }
    };
    let key = match MasterKey::from_base64(&secrets.master_key) {
        Ok(key) => key,
        Err(e) => {
            // Checked by `check_config`; kept for completeness.
            report.fail(
                "config",
                format_args!("invalid {}: {e}", Secrets::MASTER_KEY),
            );
            return None;
        }
    };
    report.ok("config", "");

    // 2. Model credentials.
    match app::check_model_credentials(&config).await {
        Ok(_) => report.ok(
            "model credentials",
            format_args!(
                "{}, {}",
                config.model_provider.kind, config.model_provider.model
            ),
        ),
        Err(e) => report.fail("model credentials", format_args!("{e:#}")),
    }

    // 3. Data directory: never created here, so a typo cannot pass with a
    //    fresh, empty database.
    if !data_dir.is_dir() {
        report.fail(
            "data_dir",
            format_args!(
                "{} does not exist or is not a directory",
                data_dir.display()
            ),
        );
        return None;
    }
    if let Err(e) = app::prepare_data_dir(&data_dir) {
        report.fail("data_dir", format_args!("{}: {e}", data_dir.display()));
        return None;
    }
    report.ok("data_dir", data_dir.display());

    // 4. Database and migrations.
    let db_path = config.database_path();
    let existed = db_path.exists();
    let store = match app::open_store(&config).await {
        Ok(store) => store,
        Err(e) => {
            report.fail("database", format_args!("{e:#}"));
            return None;
        }
    };
    let version = match store.schema_version().await {
        Ok(Some(v)) => v.to_string(),
        Ok(None) => "none".to_owned(),
        Err(e) => {
            report.fail(
                "database",
                format_args!("cannot read the schema version: {e}"),
            );
            return None;
        }
    };
    report.ok(
        "database",
        format_args!(
            "{}, {}, migrations applied, schema version {version}",
            db_path.display(),
            if existed {
                "existing"
            } else {
                "new empty database"
            }
        ),
    );

    // 5. Every value encrypted with the master key.
    match store.check_encrypted_values(&key).await {
        Ok(decrypt) => {
            for kind in &decrypt.kinds {
                let check = format!("decrypt {}", kind.kind);
                if kind.failed == 0 {
                    report.ok(&check, format_args!("{} ok", kind.ok));
                } else {
                    report.fail(
                        &check,
                        format_args!(
                            "{} of {} cannot be decrypted with {} ({} ok)",
                            kind.failed,
                            kind.ok + kind.failed,
                            Secrets::MASTER_KEY,
                            kind.ok
                        ),
                    );
                }
            }
        }
        Err(e) => report.fail("decrypt", format_args!("{e}")),
    }

    // 6. Google settings (nothing is sent to Google).
    match GoogleConnectors::from_config(&config, &secrets, &store) {
        Ok(google) => report.ok(
            "google connectors",
            match (google.gdrive.is_some(), google.gcal.is_some()) {
                (false, false) => "not configured",
                (true, false) => "drive",
                (true, true) => "drive, calendar",
                (false, true) => "calendar",
            },
        ),
        Err(e) => report.fail("google connectors", format_args!("{e:#}")),
    }

    // 6b. GitHub connector: its settings are part of the check above; the
    // host's `git` moves the agents' commits (github-connector D5).
    if let Some(github) = &config.github {
        match git_version().await {
            Ok(v) => report.ok("github connector", format_args!("app {}, {v}", github.slug)),
            Err(e) => report.fail("github connector", format_args!("`git` is required: {e}")),
        }
    }

    // 7. Container engine, runtime, tool image: read-only queries only.
    check_sandbox(&config, report).await;

    Some(Checked {
        config,
        secrets,
        store,
        key,
    })
}

/// `git --version` of the host (the GitHub connector's transfers).
async fn git_version() -> Result<String, String> {
    let out = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::process::Command::new("git")
            .arg("--version")
            .output(),
    )
    .await
    .map_err(|_| "`git --version` timed out".to_owned())?
    .map_err(|e| format!("cannot run git: {}", e.kind()))?;
    if !out.status.success() {
        return Err(format!("`git --version` exited with {}", out.status));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

async fn check_sandbox(config: &Config, report: &mut Report<'_>) {
    let runtime = config.sandbox.runtime;
    let docker = match DockerToolSandbox::connect(SandboxConfig::from_platform(config)) {
        Ok(docker) => docker,
        Err(e) => {
            report.fail("container engine", e);
            return;
        }
    };
    match app::sandbox_runtime_status(&docker, runtime).await {
        RuntimeStatus::EngineUnavailable(e) => {
            report.fail("container engine", e);
            return;
        }
        RuntimeStatus::Missing(e) => {
            report.ok("container engine", "");
            report.fail("sandbox runtime", format_args!("{e:#}"));
        }
        RuntimeStatus::Registered(app::RuntimeCheck::Isolated) => {
            report.ok("container engine", "");
            report.ok("sandbox runtime", runtime);
        }
        RuntimeStatus::Registered(app::RuntimeCheck::Unisolated) => {
            report.ok("container engine", "");
            report.ok(
                "sandbox runtime",
                format_args!("{runtime}; WARNING: not gVisor, unsuitable for production"),
            );
        }
    }
    let ready = app::check_sandbox_ready(&docker).await;
    match ready.health {
        Ok(()) => report.ok("tool image", &config.runtime_image.image),
        Err(e) => report.fail("tool image", e),
    }
    match ready.user {
        Ok(user) => report.ok("tool container user", user.identity),
        Err(e) => report.fail("tool container user", e),
    }
}

/// Serves the console and API on `addr` until `shutdown`, with channels,
/// scheduler, model calls and containers off (see the module docs).
async fn serve(
    checked: Checked,
    addr: SocketAddr,
    report: &mut Report<'_>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let Checked {
        config,
        secrets,
        store,
        key,
    } = checked;
    let (cancel_runs, cancel_rx) = watch::channel(false);
    let assembly = app::assemble(AssemblyDeps {
        store: store.clone(),
        // No platform provider: no run can reach a model.
        resolver: Arc::new(PlatformResolver::new(ProviderSet::new())),
        sandbox: Arc::new(UnavailableSandbox {
            reason: "agentsd preflight: tool containers are off".to_owned(),
        }),
        gdrive_tools: None,
        drive: None,
        gcal_tools: None,
        github_tools: None,
        calendar: None,
        image_generation: None,
        // No gateway connection: the ingress is a separate process.
        bots: None,
        channels: None,
        limits: config.limits.clone(),
        tenants: config.tenants.clone(),
        data_dir: config.data_dir.clone(),
        pricing: config.platform_pricing(),
        platform_model: Some(config.platform_model()),
        cancel_runs: cancel_rx,
        clock: Arc::new(SystemClock),
        http: reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()?,
        line: None,
        context_editing: None,
        compaction: None,
    })
    .await?;
    assembly.set_console_url(config.public_url.as_str());
    let egress: Arc<dyn EgressStatusSource> = Arc::new(FixedEgressStatus::default());
    let security_log = agents_store::SecurityLog::new(&store);
    // Console changes are logged to the snapshot's `tenant_events` only;
    // bot states are read from its `discord_connections` (no ingress runs).
    let cursor = assembly.events.cursor().await;
    let events = Arc::new(TenantEventHub::runner_only(
        store.clone(),
        assembly.runner.clone(),
        cursor,
    ));
    let status = Arc::new(StoreBotStatus::new(
        store.clone(),
        Arc::new(agents_web::console::SystemClock),
        None,
    ));
    if let Err(e) = status.refresh().await {
        tracing::warn!(error = %e, "preflight: cannot read the bot connection states");
    }
    let console = app::console_deps(
        &config,
        &secrets,
        &store,
        &key,
        &assembly,
        app::ConsoleRuntime {
            status,
            shared_bot: config.shared_bot.is_some(),
            events,
            egress,
            github: None,
        },
        &security_log,
    );
    let console_on = console.is_some();
    let web = app::bind_web(
        &config,
        PublicRouter::new(),
        console,
        &security_log,
        &addr.to_string(),
    )
    .await?;
    let bound = web.public_addr()?;
    report.line(format_args!(
        "serving: http://{bound} ({}; channels, scheduler, model calls and containers are off); \
         stop with SIGTERM or Ctrl-C",
        if console_on {
            "console and API"
        } else {
            "API only, no [console] section"
        }
    ));
    let result = web.run(shutdown).await;
    cancel_runs.send_replace(true);
    result?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serve_accepts_only_loopback_ip_addresses() {
        for ok in ["127.0.0.1:8081", "127.0.0.2:1", "[::1]:8081", "127.0.0.1:0"] {
            assert!(parse_serve_addr(ok).is_ok(), "{ok}");
        }
        for bad in [
            "0.0.0.0:8081",
            "[::]:8081",
            "192.168.1.2:8081",
            "203.0.113.7:80",
            "localhost:8081",
            "127.0.0.1",
            "",
        ] {
            assert!(parse_serve_addr(bad).is_err(), "{bad}");
        }
        assert!(
            parse_serve_addr("0.0.0.0:8081")
                .unwrap_err()
                .contains("loopback")
        );
    }

    #[test]
    fn report_counts_failures_and_ends_with_the_result() {
        let mut buf = Vec::new();
        let mut report = Report {
            out: &mut buf,
            failed: 0,
        };
        report.ok("config", "");
        report.ok("database", "x");
        assert!(report.finish());
        report.fail("tool image", "missing");
        report.fail("decrypt tenant_bots", "1 of 1");
        assert!(!report.finish());
        let text = String::from_utf8(buf).unwrap();
        assert_eq!(
            text,
            "config: ok\ndatabase: ok (x)\npreflight: OK\ntool image: FAILED: missing\n\
             decrypt tenant_bots: FAILED: 1 of 1\npreflight: FAILED (2 checks failed)\n"
        );
    }
}
