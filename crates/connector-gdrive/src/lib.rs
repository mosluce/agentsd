//! agents-connector-gdrive: Google Drive access for agents (design D7/D8).
//!
//! Every operation is scoped by tenant and agent: signed links carry the
//! tenant id and agent key, and credentials and the file allow-list are only
//! ever reached through the agent's own [`AgentStore`] (`tenant.agent(key)`),
//! so an agent of another tenant, even with the same slug, sees nothing.
//!
//! * [`DriveService`] backs the `/drive connect|pick|disconnect` commands: it
//!   issues signed, time-limited links and disconnects agents.
//! * [`Gdrive::router`] serves the public OAuth + Picker pages; merge it into
//!   the platform's `PublicRouter`.
//! * [`Gdrive::tools`] returns the `gdrive_*` platform tools of the agent
//!   loop; they run in the platform process.
//!
//! Only the `drive.file` scope is ever requested. Refresh tokens are stored
//! encrypted (via the store's `MasterKey`); access tokens live only in this
//! process's memory and in the browser of the user running the Picker. No
//! Google credential is ever handed to an agent's container: the tools run
//! in the platform process and only their text results reach the model.

mod connector;
mod drive_api;
mod edit;
mod folder_locks;
mod scoped;
mod service;
mod settings;
mod sharing;
mod tokens;
mod tools;
mod upload_api;
mod web;

use std::sync::{Arc, OnceLock};

use agents_core::{AgentKey, TenantId};
use agents_store::{AgentStore, SecurityLog, Store, StoreError};

pub use connector::GdriveConnector;
pub use service::{CONSOLE_PAGE_SIZE, Disconnected, DriveError, DriveListPage, DriveService};
pub use settings::{
    CONNECTOR_ID, DRIVE_FILE_SCOPE, GdriveSettings, GoogleEndpoints, SettingsError,
};
pub use sharing::{LinkSharing, SharedFile, SharingFailure, drive_link};
pub use upload_api::{PreparedUpload, UploadTarget, UploadedFile};
pub use web::{CALLBACK_PATH, CONNECT_PATH, PICKER_FILES_PATH, PICKER_PATH};

use agents_google_oauth::{OAuthClient, PendingAuthorizations, TokenCache};

/// The Google Drive integration: one shared state behind the connector, the
/// command service and the public web routes.
#[derive(Clone)]
pub struct Gdrive {
    inner: Arc<Inner>,
}

pub(crate) struct Inner {
    pub(crate) settings: GdriveSettings,
    pub(crate) store: Store,
    pub(crate) http: reqwest::Client,
    pub(crate) oauth: OAuthClient,
    pub(crate) tokens: TokenCache,
    pub(crate) pending: PendingAuthorizations,
    /// Where connections are recorded (security-hardening D6); unset
    /// records nothing.
    pub(crate) security_log: OnceLock<SecurityLog>,
    /// Serializes `folder_path` find-or-create per folder (see
    /// [`folder_locks`]).
    pub(crate) folder_locks: folder_locks::FolderLocks,
}

impl Gdrive {
    pub fn new(settings: GdriveSettings, store: Store) -> Result<Self, SettingsError> {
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
        let pending =
            PendingAuthorizations::new(PendingAuthorizations::DEFAULT_CAPACITY, settings.link_ttl);
        Ok(Self {
            inner: Arc::new(Inner {
                settings,
                store,
                http,
                oauth,
                tokens: TokenCache::default(),
                pending,
                security_log: OnceLock::new(),
                folder_locks: folder_locks::FolderLocks::default(),
            }),
        })
    }

    /// The Drive operations behind the `gdrive_*` tools (also callable
    /// directly, e.g. from tests).
    pub fn connector(&self) -> Arc<GdriveConnector> {
        Arc::new(GdriveConnector::new(self.inner.clone()))
    }

    /// The `gdrive_*` platform tools for the agent loop (they run in the
    /// platform process, never in the sandbox).
    pub fn tools(&self) -> Vec<Arc<dyn agents_core::tool::Tool>> {
        tools::tools(self.connector())
    }

    /// Backend of the `/drive` commands.
    pub fn service(&self) -> DriveService {
        DriveService::new(self.inner.clone())
    }

    /// Public routes (OAuth start/callback, Picker page and its POST
    /// endpoint), to be merged into the platform's `PublicRouter`.
    pub fn router(&self) -> axum::Router {
        web::router(self.inner.clone())
    }

    /// Record Google Drive connections into `log` (security-hardening
    /// D6). Only the first call takes effect.
    pub fn set_security_log(&self, log: SecurityLog) {
        let _ = self.inner.security_log.set(log);
    }
}

impl Inner {
    /// `agent`'s own store, resolved through its tenant: `None` if the agent
    /// does not exist **in that tenant** (an agent of another tenant with the
    /// same slug or key is indistinguishable from a missing one).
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
