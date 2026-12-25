//! Shared Google OAuth 2.0 support for the Google connectors (Drive, Calendar):
//! PKCE authorization URLs, code exchange, refresh, revocation, the per-agent
//! access-token cache and pending-authorization bookkeeping.
//!
//! * [`GoogleEndpoints`]: Google's OAuth and API endpoints (configurable so
//!   tests can point them at a local mock with [`GoogleEndpoints::under`]).
//! * [`OAuthClient`]: authorization URL (PKCE S256, offline access, forced
//!   consent, caller-chosen scopes), code exchange, refresh and revocation.
//! * [`TokenCache`]: per-agent access tokens kept only in memory, refreshed
//!   from a refresh token obtained through a [`RefreshTokenSource`] (each
//!   connector reads its own credential table).
//! * [`PendingAuthorizations`]: OAuth flows waiting for Google's callback,
//!   keyed by the random `state`, bounded in size and lifetime.

mod endpoints;
mod oauth;
mod pending;
mod tokens;

pub use endpoints::GoogleEndpoints;
pub use oauth::{OAuthClient, OAuthError, TokenResponse, pkce_pair, transport};
pub use pending::{PendingAuthorization, PendingAuthorizations};
pub use tokens::{EXPIRY_MARGIN, RefreshTokenSource, TokenCache, TokenError};
