//! The platform side of the shared LINE official account (line-shared-oa):
//! starting the [`LineService`] at `agentsd run` ([`start_line`]), the
//! chat handler behind LINE events ([`LineHandlers`]), the console's view
//! of the OA ([`ConsoleLine`]) and the scheduler's check that a LINE group
//! destination is still claimed by the schedule's tenant
//! ([`LineDeliveryCheck`]).

use std::sync::Arc;

use agents_channel_line::dispatch::TenantHandlers;
use agents_channel_line::{HttpLineApi, LineService, LineServiceDeps};
use agents_core::TenantId;
use agents_core::channel::InboundHandler;
use agents_core::config::{Config, LineSettings};
use agents_scheduler::{DeliveryCheck, ScheduleDelivery};
use agents_store::Store;
use agents_web::console::LineConsole;
use async_trait::async_trait;
use tokio::sync::watch;

use crate::chat::ChatHandler;

/// Starts the LINE side when `[line]` is enabled and both secrets are in
/// the environment ([`LineSettings::from_env`]). The access token is
/// checked with LINE first; when that fails LINE stays disabled (an error
/// is logged, Discord and the console are unaffected) and `None` is
/// returned. Background tasks stop with `shutdown`. Secrets are never
/// logged.
pub async fn start_line(
    config: &Config,
    store: &Store,
    http: reqwest::Client,
    shutdown: watch::Receiver<bool>,
) -> Option<Arc<LineService>> {
    let settings = LineSettings::from_env(config)?;
    let api = Arc::new(HttpLineApi::new(http, settings.access_token()));
    let deps = LineServiceDeps {
        settings,
        api,
        store: store.clone(),
        console_url: console_base(config.public_url.as_str()),
        data_base: agents_channel_line::api::DATA_BASE.to_owned(),
    };
    match LineService::start(deps, shutdown).await {
        Ok(line) => {
            tracing::info!(oa = %line.bot_info().basic_id, "LINE official account connected");
            Some(line)
        }
        Err(e) => {
            tracing::error!(error = %e, "cannot use the LINE access token; LINE disabled");
            None
        }
    }
}

/// `public_url` without a trailing slash: the base links are built on.
pub fn console_base(public_url: &str) -> String {
    public_url.trim_end_matches('/').to_owned()
}

/// The console page where a workspace's LINE groups are bound.
pub fn line_page_url(console_base: &str, tenant: TenantId) -> String {
    format!("{console_base}/console/w/{tenant}/line")
}

/// The chat handler of each tenant, for LINE events.
pub struct LineHandlers(pub Arc<ChatHandler>);

impl TenantHandlers for LineHandlers {
    fn handler(&self, tenant: TenantId) -> Arc<dyn InboundHandler> {
        Arc::new(self.0.for_tenant(tenant))
    }
}

/// The console's view of the OA.
pub struct ConsoleLine(pub Arc<LineService>);

impl LineConsole for ConsoleLine {
    fn oa_name(&self) -> String {
        self.0.bot_info().display_name.clone()
    }

    fn add_friend_url(&self) -> String {
        self.0.bot_info().add_friend_url()
    }

    fn basic_id(&self) -> Option<String> {
        Some(self.0.bot_info().basic_id.clone()).filter(|id| !id.is_empty())
    }

    fn group_limits(&self) -> (u32, u32) {
        self.0.group_limits()
    }

    fn wake_departures(&self) {
        self.0.wake_departures();
    }
}

/// Scheduled runs into a LINE group run only while the schedule's tenant
/// still holds the group (scheduled-tasks: "LINE 群組已不屬於租戶"); a
/// released group (or one the OA was removed from) fails the run as a
/// delivery failure without executing the prompt. Other destinations pass.
/// A store error fails closed (the run is recorded as not delivered).
pub struct LineDeliveryCheck {
    pub store: Store,
}

/// Recorded on a run whose LINE group is no longer the tenant's.
pub const LINE_GROUP_GONE: &str = "the LINE group is no longer claimed by this workspace";

#[async_trait]
impl DeliveryCheck for LineDeliveryCheck {
    async fn check(&self, tenant: TenantId, destination: &ScheduleDelivery) -> Result<(), String> {
        let ScheduleDelivery::Channel {
            channel_kind,
            channel_id,
        } = destination
        else {
            return Ok(());
        };
        if channel_kind != agents_channel_line::KIND {
            return Ok(());
        }
        match self.store.tenant(tenant).line_group_claim(channel_id).await {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(LINE_GROUP_GONE.to_owned()),
            Err(e) => {
                tracing::warn!(%tenant, error = %e, "cannot check the LINE group of a schedule");
                Err("the LINE group could not be checked".to_owned())
            }
        }
    }
}
