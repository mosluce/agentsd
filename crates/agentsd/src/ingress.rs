//! `agentsd ingress`: the process that receives inbound events
//! (inbound-ingress-split D1) and saves them in `inbound_events` for the
//! worker (`agentsd run`).
//!
//! It runs:
//!
//! - the [`BotSupervisor`] with every tenant's own bot and the platform
//!   shared bot, through an ingress-only connector
//!   ([`SerenityConnector::ingress`]): messages and interactions are saved
//!   in the queue ([`InboundQueue`]), connection states are written to
//!   `discord_connections`;
//! - [`IngressEvents`]: tenant changes from `tenant_events`, plus the full
//!   reconcile every five minutes ([`BotSupervisor::reconcile`]);
//! - with `[line]` enabled and `LINE_CHANNEL_SECRET` set, a web listener on
//!   `[ingress] listen` serving only `POST /webhooks/line`, with the same
//!   hardening as the main listener (header and body limits, timeouts,
//!   client IP header) and the same listen address rule.
//!
//! It never applies migrations (D10): the database is opened with
//! [`Store::open_existing`], retried every [`OPEN_RETRY`] while the worker
//! has not migrated it yet. It needs no model credentials, sandbox or
//! Google: only the master key (bot tokens), `DISCORD_BOT_TOKEN` and the
//! LINE channel secret.
//!
//! The same pieces run inside `agentsd run` in embedded mode
//! ([`start_bots`]).
//!
//! On SIGTERM / SIGINT the web listener stops first, then the supervisor
//! (which marks its connection rows `offline`), within [`STOP_BUDGET`].

use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use agents_channel_discord::{
    BotSupervisor, ConnectionReport, InboundQueue, InboundSink, SerenityConnector, SharedBot,
    StoreBotRegistry, StoreConnectionStates, SupervisorOptions,
};
use agents_core::config::{Config, IngressMode, LineSettings, Secrets, SharedBotSettings};
use agents_store::{MasterKey, Store, StoreError};
use agents_web::{PublicRouter, WebServer, WebSettings};
use anyhow::Context;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::app::{build_shared_bot, check_listen, shutdown_signal};
use crate::ingress_events::IngressEvents;

/// How often the database is tried again while it is not migrated yet.
pub const OPEN_RETRY: Duration = Duration::from_secs(5);
/// How long the web listener may take to drain at shutdown.
const WEB_DRAIN: Duration = Duration::from_secs(5);
/// How long the supervisor may take to close its connections at shutdown.
const SUPERVISOR_STOP: Duration = Duration::from_secs(8);
/// The whole shutdown stays within this (systemd `TimeoutStopSec=15`).
pub const STOP_BUDGET: Duration = Duration::from_secs(15);

/// Starts the bot supervisor of the ingress: every tenant's own bot and the
/// shared bot (if any), saving their events in `sink` and reporting their
/// connection states to `discord_connections`.
pub fn start_bots(
    config: &Config,
    store: &Store,
    key: &MasterKey,
    shared: Option<SharedBot>,
    sink: Arc<dyn InboundSink>,
    options: SupervisorOptions,
) -> (BotSupervisor, JoinHandle<()>) {
    let connector = SerenityConnector::ingress(sink);
    let connector = match &shared {
        Some(bot) => connector.with_shared(bot.resolver.clone(), config.public_url.to_string()),
        None => connector,
    };
    let report = ConnectionReport::new(Arc::new(StoreConnectionStates::new(store.clone())));
    BotSupervisor::spawn_reporting(
        Arc::new(StoreBotRegistry::new(store.clone(), key.clone())),
        Arc::new(connector),
        options,
        shared,
        Some(report),
    )
}

/// The LINE channel secret the ingress verifies webhooks with: `None` when
/// `[line]` is absent or disabled, or (logged) when `LINE_CHANNEL_SECRET`
/// is missing. The access token is not needed here. Never logged.
pub fn line_secret(config: &Config, vars: &HashMap<String, String>) -> Option<String> {
    config.line.as_ref().filter(|l| l.enabled)?;
    match vars
        .get(LineSettings::LINE_CHANNEL_SECRET)
        .filter(|v| !v.is_empty())
    {
        Some(secret) => Some(secret.clone()),
        None => {
            tracing::error!(
                "[line] is enabled but {} is not set; the ingress does not receive LINE webhooks",
                LineSettings::LINE_CHANNEL_SECRET
            );
            None
        }
    }
}

/// The master key (`AGENTS_MASTER_KEY`), which decrypts the bot tokens.
pub fn master_key(vars: &HashMap<String, String>) -> anyhow::Result<MasterKey> {
    let raw = vars
        .get(Secrets::MASTER_KEY)
        .filter(|v| !v.is_empty())
        .with_context(|| format!("{} is not set", Secrets::MASTER_KEY))?;
    MasterKey::from_base64(raw).with_context(|| format!("invalid {}", Secrets::MASTER_KEY))
}

/// Opens the database without migrating it, trying again every `retry`
/// (with a warning) while the worker has not applied the migrations this
/// version needs. Any other error is returned. `None` when `shutdown`
/// resolves first.
pub async fn open_when_migrated(
    path: &Path,
    retry: Duration,
    shutdown: impl Future<Output = ()>,
) -> anyhow::Result<Option<Store>> {
    tokio::pin!(shutdown);
    loop {
        match Store::open_existing(path).await {
            Ok(store) => return Ok(Some(store)),
            Err(StoreError::SchemaTooOld { found, required }) => {
                tracing::warn!(
                    found,
                    required,
                    retry_secs = retry.as_secs_f64(),
                    "the database is not migrated yet (agentsd run applies the migrations); trying again"
                );
            }
            Err(e) => {
                return Err(e).with_context(|| format!("cannot open {}", path.display()));
            }
        }
        tokio::select! {
            () = tokio::time::sleep(retry) => {}
            () = &mut shutdown => return Ok(None),
        }
    }
}

/// What [`serve`] runs with.
pub struct IngressDeps {
    pub config: Config,
    pub store: Store,
    pub key: MasterKey,
    /// The LINE channel secret ([`line_secret`]); `None`: no web listener.
    pub line_secret: Option<String>,
    /// The platform shared bot ([`build_shared_bot`]).
    pub shared: Option<SharedBot>,
    pub options: SupervisorOptions,
}

/// Runs the ingress until `shutdown` resolves (a clean stop) or one of its
/// components fails (an error, after the same stop sequence).
pub async fn serve(deps: IngressDeps, shutdown: impl Future<Output = ()>) -> anyhow::Result<()> {
    let IngressDeps {
        config,
        store,
        key,
        line_secret,
        shared,
        options,
    } = deps;
    let shared_bot = shared.is_some();
    let queue: Arc<dyn InboundSink> = Arc::new(InboundQueue::new(store.clone(), None));
    let (supervisor, mut supervisor_task) =
        start_bots(&config, &store, &key, shared, queue, options);
    let events = IngressEvents::start(store.clone(), Arc::new(supervisor.clone()))
        .await
        .context("cannot read the tenant event log")?
        .with_reconcile(Arc::new(supervisor.clone()));
    let (stop_events, events_rx) = watch::channel(false);
    let events_task = tokio::spawn(events.run(wait_true(events_rx)));

    let (stop_web, web_rx) = watch::channel(false);
    let mut web_task =
        match line_secret {
            Some(secret) => {
                let public = PublicRouter::new().merge(
                    agents_channel_line::webhook::ingress_router(secret.into_bytes(), &store, None),
                );
                let settings = WebSettings::from_config(&config.server, &config.rate_limits);
                let web = WebServer::bind(config.ingress.listen.as_str(), public, settings).await?;
                let addr = web.public_addr()?;
                tracing::info!(
                    mode = "ingress",
                    listen = %addr,
                    line = true,
                    shared_bot,
                    "agentsd ingress is running"
                );
                Some(tokio::spawn(web.run(wait_true(web_rx))))
            }
            None => {
                tracing::info!(
                    mode = "ingress",
                    listen = "none",
                    line = false,
                    shared_bot,
                    "agentsd ingress is running (no LINE webhook listener)"
                );
                None
            }
        };

    let mut web_done = false;
    let failure: Option<&'static str> = tokio::select! {
        () = shutdown => {
            tracing::info!("ingress shutdown requested");
            None
        }
        res = &mut supervisor_task => {
            match res {
                Ok(()) => tracing::error!("the bot supervisor stopped"),
                Err(e) => tracing::error!(error = %e, "the bot supervisor task failed"),
            }
            Some("the bot supervisor stopped unexpectedly")
        }
        res = async {
            match web_task.as_mut() {
                Some(task) => task.await,
                None => std::future::pending().await,
            }
        } => {
            web_done = true;
            match res {
                Ok(Ok(())) => tracing::error!("the ingress web listener stopped"),
                Ok(Err(e)) => tracing::error!(error = %e, "the ingress web listener failed"),
                Err(e) => tracing::error!(error = %e, "the ingress web listener task failed"),
            }
            Some("the ingress web listener stopped unexpectedly")
        }
    };

    // Stop taking webhooks, then close the gateway connections.
    let _ = stop_web.send(true);
    if let Some(task) = web_task.filter(|_| !web_done)
        && tokio::time::timeout(WEB_DRAIN, task).await.is_err()
    {
        tracing::warn!("the ingress web listener did not close in time");
    }
    let _ = stop_events.send(true);
    let _ = events_task.await;
    if tokio::time::timeout(SUPERVISOR_STOP, supervisor.stop())
        .await
        .is_err()
    {
        tracing::warn!("the bot connections did not close in time");
    }
    supervisor_task.abort();
    tracing::info!("agentsd ingress stopped");
    match failure {
        Some(reason) => anyhow::bail!("{reason}; see the log above"),
        None => Ok(()),
    }
}

/// `agentsd ingress`.
pub async fn run(config_path: &Path) -> anyhow::Result<()> {
    let config = Config::load(config_path)?;
    check_listen("[ingress]", &config.ingress.listen, &config.server).await?;
    let vars: HashMap<String, String> = std::env::vars().collect();
    let key = master_key(&vars)?;
    if config.ingress.mode == IngressMode::Embedded {
        // `agentsd run` serves the bots and the webhook itself; a second
        // set of gateway connections would receive every event twice.
        tracing::warn!(
            mode = "embedded",
            "[ingress] mode = \"embedded\": agentsd run receives the events itself, so this ingress stays idle; set mode = \"external\" to use it"
        );
        shutdown_signal().await;
        return Ok(());
    }
    let Some(store) =
        open_when_migrated(&config.database_path(), OPEN_RETRY, shutdown_signal()).await?
    else {
        return Ok(());
    };
    let line_secret = line_secret(&config, &vars);
    let shared =
        build_shared_bot(&config, SharedBotSettings::resolve(&config, &vars), &store).await;
    serve(
        IngressDeps {
            config,
            store,
            key,
            line_secret,
            shared,
            options: SupervisorOptions::default(),
        },
        shutdown_signal(),
    )
    .await
}

async fn wait_true(mut rx: watch::Receiver<bool>) {
    let _ = rx.wait_for(|v| *v).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = r#"
data_dir = "data"
public_url = "https://agents.example.com"
[runtime_image]
image = "agents-tools:dev"
[model_provider]
kind = "anthropic"
model = "claude-opus-5-5"
[model_provider.price]
input_per_mtok_micros = 1
output_per_mtok_micros = 1
cache_write_per_mtok_micros = 1
cache_read_per_mtok_micros = 1
"#;

    fn vars(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn line_secret_needs_line_enabled_and_the_secret_only() {
        let off = Config::parse(BASE).unwrap();
        let secret = vars(&[(LineSettings::LINE_CHANNEL_SECRET, "s3cret")]);
        assert!(line_secret(&off, &secret).is_none());
        let on = Config::parse(&format!("{BASE}[line]\nenabled = true\n")).unwrap();
        // No access token needed.
        assert_eq!(line_secret(&on, &secret).as_deref(), Some("s3cret"));
        assert!(line_secret(&on, &vars(&[])).is_none());
        assert!(line_secret(&on, &vars(&[(LineSettings::LINE_CHANNEL_SECRET, "")])).is_none());
    }

    #[test]
    fn master_key_is_required_and_never_echoed() {
        let err = master_key(&vars(&[])).unwrap_err().to_string();
        assert!(err.contains(Secrets::MASTER_KEY), "{err}");
        let err = master_key(&vars(&[(Secrets::MASTER_KEY, "SECRET-not-base64")]))
            .unwrap_err()
            .to_string();
        assert!(!err.contains("SECRET"), "{err}");
        master_key(&vars(&[(
            Secrets::MASTER_KEY,
            "QUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUE=",
        )]))
        .unwrap();
    }

    /// 5.4: `[ingress] listen` follows the main listener's rule.
    #[tokio::test]
    async fn ingress_listen_refuses_public_addresses_unless_allowed() {
        let cfg = |extra: &str| Config::parse(&format!("{BASE}{extra}")).unwrap();
        let check = |c: Config| async move {
            check_listen("[ingress]", &c.ingress.listen, &c.server).await
        };
        check(cfg("")).await.unwrap();
        check(cfg("[ingress]\nlisten = \"127.0.0.1:18091\"\n"))
            .await
            .unwrap();
        let err = check(cfg("[ingress]\nlisten = \"0.0.0.0:8081\"\n"))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("[ingress] listen"), "{err}");
        assert!(err.contains("allow_public_listen = true"), "{err}");
        check(cfg(
            "[server]\nallow_public_listen = true\n[ingress]\nlisten = \"0.0.0.0:8081\"\n",
        ))
        .await
        .unwrap();
    }

    /// D10: an unmigrated database is retried (not migrated by the
    /// ingress) until the worker migrates it.
    #[tokio::test]
    async fn open_waits_for_the_worker_to_migrate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agents.db");
        // An existing database without migrations.
        drop(std::fs::File::create(&path).unwrap());
        let opener = tokio::spawn({
            let path = path.clone();
            async move {
                open_when_migrated(
                    &path,
                    Duration::from_millis(20),
                    std::future::pending::<()>(),
                )
                .await
            }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!opener.is_finished(), "still waiting for the migrations");
        // The worker migrates.
        drop(Store::open(&path).await.unwrap());
        let store = tokio::time::timeout(Duration::from_secs(5), opener)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(store.is_some());
    }

    #[tokio::test]
    async fn open_stops_waiting_at_shutdown_and_fails_on_other_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agents.db");
        drop(std::fs::File::create(&path).unwrap());
        let opened = open_when_migrated(&path, Duration::from_secs(60), async {
            tokio::time::sleep(Duration::from_millis(50)).await;
        })
        .await
        .unwrap();
        assert!(opened.is_none());
        // A missing file is not created and is an error.
        let missing = dir.path().join("missing.db");
        assert!(
            open_when_migrated(&missing, OPEN_RETRY, std::future::pending::<()>())
                .await
                .is_err()
        );
        assert!(!missing.exists());
    }
}
