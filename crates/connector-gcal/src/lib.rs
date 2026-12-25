//! agents-connector-gcal: each agent creates and manages its own secondary
//! Google calendars on demand (design D2–D6 of `google-calendar-connector`,
//! gcal-multi-calendar).
//!
//! Every operation is scoped by tenant and agent: signed links carry the
//! tenant id and agent key, and credentials and the agent's calendar records
//! are only ever reached through the agent's own [`AgentStore`]
//! (`tenant.agent(key)`). The records are the whitelist of calendars the
//! tools may touch.
//!
//! * [`CalendarService`] backs the console's "Google services" tab: signed,
//!   time-limited connect links, the calendar list, rename / set default /
//!   remove, and disconnecting (without revoking at Google, so the same
//!   account's Drive grant is untouched).
//! * [`Gcal::router`] serves the public OAuth start/callback pages; merge it
//!   into the platform's `PublicRouter`. A successful callback only stores
//!   the credential; no calendar is created.
//! * [`Gcal::tools`] returns the `gcal_*` platform tools of the agent loop;
//!   they run in the platform process.
//!
//! Only the `calendar.app.created` scope is ever requested, in a grant of its
//! own (no `include_granted_scopes`). Refresh tokens are stored encrypted
//! (via the store's `MasterKey`); access tokens live only in this process's
//! memory. No Google credential is ever handed to an agent's container.

mod calendar_api;
mod calendars;
mod events;
mod service;
mod settings;
mod tokens;
mod tools;
mod web;

use std::sync::{Arc, OnceLock};

use agents_core::{AgentKey, TenantId};
use agents_store::{AgentStore, SecurityLog, Store, StoreError};

pub use service::{
    CalendarDisconnected, CalendarError, CalendarInfo, CalendarService, CalendarStatus,
    MAX_CALENDAR_NAME_CHARS,
};
pub use settings::{
    CALENDAR_APP_CREATED_SCOPE, CONNECTOR_ID, GcalSettings, GoogleEndpoints, SettingsError,
};
pub use tools::TOOL_NAMES;
pub use web::{CALLBACK_PATH, CONNECT_PATH};

use agents_google_oauth::{OAuthClient, PendingAuthorizations, TokenCache};
use calendar_api::CalendarApi;
use calendars::CalendarLocks;

/// The Google Calendar integration: one shared state behind the tools, the
/// command service and the public web routes.
#[derive(Clone)]
pub struct Gcal {
    inner: Arc<Inner>,
}

pub(crate) struct Inner {
    pub(crate) settings: GcalSettings,
    pub(crate) store: Store,
    pub(crate) oauth: OAuthClient,
    pub(crate) api: CalendarApi,
    pub(crate) tokens: TokenCache,
    pub(crate) pending: PendingAuthorizations,
    /// Per-agent locks around creating and renaming calendars
    /// (gcal-multi-calendar D4).
    pub(crate) calendar_locks: CalendarLocks,
    /// Where connections are recorded (security-hardening D6); unset
    /// records nothing.
    pub(crate) security_log: OnceLock<SecurityLog>,
}

impl Gcal {
    pub fn new(settings: GcalSettings, store: Store) -> Result<Self, SettingsError> {
        let http = reqwest::Client::builder()
            .timeout(settings.http_timeout)
            // Never follow redirects with a bearer token attached.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| SettingsError::Invalid(format!("cannot build HTTP client: {e}")))?;
        let oauth = OAuthClient::new(
            http.clone(),
            &settings.endpoints,
            settings.client_id.clone(),
            settings.client_secret.clone(),
        );
        let api = CalendarApi::new(http, settings.endpoints.calendar_api.clone());
        let pending =
            PendingAuthorizations::new(PendingAuthorizations::DEFAULT_CAPACITY, settings.link_ttl);
        Ok(Self {
            inner: Arc::new(Inner {
                settings,
                store,
                oauth,
                api,
                tokens: TokenCache::default(),
                pending,
                calendar_locks: CalendarLocks::default(),
                security_log: OnceLock::new(),
            }),
        })
    }

    /// The `gcal_*` platform tools for the agent loop (they run in the
    /// platform process, never in the sandbox).
    pub fn tools(&self) -> Vec<Arc<dyn agents_core::tool::Tool>> {
        tools::tools(self.inner.clone())
    }

    /// Backend of the console's Google Calendar section.
    pub fn service(&self) -> CalendarService {
        CalendarService::new(self.inner.clone())
    }

    /// Public routes (`/calendar/connect`, `/calendar/callback`), to be
    /// merged into the platform's `PublicRouter`.
    pub fn router(&self) -> axum::Router {
        web::router(self.inner.clone())
    }

    /// Record Google Calendar connections into `log` (security-hardening
    /// D6). Only the first call takes effect.
    pub fn set_security_log(&self, log: SecurityLog) {
        let _ = self.inner.security_log.set(log);
    }
}

impl Inner {
    /// `agent`'s own store, resolved through its tenant: `None` if the agent
    /// does not exist **in that tenant**.
    pub(crate) async fn agent_store(
        &self,
        tenant: TenantId,
        agent: AgentKey,
    ) -> Result<Option<AgentStore>, StoreError> {
        match self.store.tenant(tenant).agent(agent).await {
            Ok(store) => Ok(Some(store)),
            Err(StoreError::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }
}
