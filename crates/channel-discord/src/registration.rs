//! Registering a tenant's Discord bot token (multi-tenancy design D6, D13;
//! used by the console).
//!
//! [`BotRegistrar::register`] validates the token against Discord before
//! anything is stored:
//!
//! 1. `GET /users/@me` must succeed and describe a bot user (its id is the
//!    `bot_user_id` that may only be registered to one tenant);
//! 2. `GET /applications/@me` gives the application id and flags, from which
//!    the Message Content Intent is detected (`GATEWAY_MESSAGE_CONTENT` or
//!    `GATEWAY_MESSAGE_CONTENT_LIMITED`). The platform shared bot's
//!    application is refused like a bot of another workspace
//!    (shared-discord-bot D6);
//! 3. the token is stored encrypted under the master key, and only the
//!    masked [`BotInfo`] plus the intent flag are returned. With the intent
//!    off the bot is stored with status `intent_missing`. A tenant that was
//!    on the shared bot has its claims moved to its allowed servers in the
//!    same transaction.
//!
//! The token never appears in errors, logs or return values. After a
//! successful registration the caller notifies the
//! [`crate::BotSupervisor`] ([`crate::SupervisorEvent::BotChanged`]), which
//! also makes the shared bot leave the released guilds.

use agents_core::TenantId;
use agents_store::{BotInfo, BotStatus, MasterKey, NewBot, SecretString, Store, StoreError};

pub use crate::rest::{DISCORD_API_BASE, GATEWAY_MESSAGE_CONTENT, GATEWAY_MESSAGE_CONTENT_LIMITED};
use crate::rest::{DiscordRest, RestError, has_message_content};

/// Accepted token length (Discord tokens are about 70 characters today; the
/// check is deliberately loose and only catches obvious mis-pastes).
const TOKEN_LEN: std::ops::RangeInclusive<usize> = 50..=100;

/// A registered bot as the console may show it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredBot {
    /// Masked: never contains the token.
    pub info: BotInfo,
    /// Whether the application has the Message Content Intent enabled.
    pub message_content_intent: bool,
    /// Guilds the tenant had claimed on the platform shared bot, now moved
    /// to its allowed servers (shared-discord-bot D6). The shared bot
    /// leaves them when the supervisor handles the `BotChanged` event.
    pub released_guilds: Vec<String>,
}

/// Why a token was not registered. None of the variants carries the token.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RegisterError {
    #[error("this doesn't look like a bot token")]
    TokenFormat,
    #[error("Discord didn't accept this token")]
    TokenInvalid,
    /// Registered to another tenant, or the platform shared bot
    /// (deliberately not saying which).
    #[error("this bot is already connected to another workspace")]
    AlreadyRegistered,
    #[error("cannot reach Discord; the token was not saved")]
    DiscordUnavailable,
    #[error("no bot is registered")]
    NotRegistered,
    #[error("something went wrong; the token was not saved")]
    Internal,
}

impl RegisterError {
    /// The console message key (`docs/console-ux.md` §7.8).
    pub fn message_key(&self) -> &'static str {
        match self {
            Self::TokenFormat => "bot-error-token-format",
            Self::TokenInvalid => "bot-error-token-invalid",
            Self::AlreadyRegistered => "bot-error-token-taken",
            Self::DiscordUnavailable => "bot-error-discord-unavailable",
            Self::NotRegistered => "bot-status-none",
            Self::Internal => "error-internal",
        }
    }
}

/// Validates and stores bot tokens.
#[derive(Clone)]
pub struct BotRegistrar {
    rest: DiscordRest,
    store: Store,
    key: MasterKey,
    /// The platform shared bot's application id: never registrable.
    shared_application: Option<String>,
}

impl BotRegistrar {
    pub fn new(store: Store, key: MasterKey) -> Self {
        Self {
            rest: DiscordRest::new(),
            store,
            key,
            shared_application: None,
        }
    }

    /// Uses another API base URL (tests: a local mock server).
    pub fn with_api_base(mut self, base: impl Into<String>) -> Self {
        self.rest = self.rest.with_api_base(base);
        self
    }

    /// Refuses tokens of the platform shared bot's application (its
    /// application id, i.e. `[console] client_id` while `[shared_bot]` is
    /// enabled) with [`RegisterError::AlreadyRegistered`].
    pub fn with_shared_application(mut self, application_id: Option<String>) -> Self {
        self.shared_application = application_id.filter(|id| !id.is_empty());
        self
    }

    /// Validates `token` with Discord and stores it for `tenant`, replacing
    /// the previous bot. On any error nothing is changed.
    pub async fn register(
        &self,
        tenant: TenantId,
        token: &str,
    ) -> Result<RegisteredBot, RegisterError> {
        let token = token.trim();
        if !TOKEN_LEN.contains(&token.chars().count()) || token.chars().any(char::is_whitespace) {
            return Err(RegisterError::TokenFormat);
        }
        let user = self.rest.current_user(token).await.map_err(rest_error)?;
        if !user.bot {
            // A user account token: never accept it.
            return Err(RegisterError::TokenInvalid);
        }
        let app = self
            .rest
            .current_application(token)
            .await
            .map_err(rest_error)?;
        if self.shared_application.as_deref() == Some(app.id.as_str()) {
            tracing::info!(tenant_id = %tenant, "refused to register the platform shared bot");
            return Err(RegisterError::AlreadyRegistered);
        }
        let intent = has_message_content(app.flags);

        let ts = self.store.tenant(tenant);
        let new = NewBot {
            application_id: app.id,
            bot_user_id: user.id,
            bot_name: user.username,
            token: SecretString::new(token),
        };
        // Same as `set_bot` for an `own` tenant; a `shared` one also has its
        // claims moved to its allowed servers, atomically.
        let (mut info, released_guilds) = match ts.register_bot_from_shared(&self.key, &new).await {
            Ok(done) => done,
            Err(StoreError::BotAlreadyRegistered) => {
                tracing::info!(tenant_id = %tenant, "bot already registered elsewhere");
                return Err(RegisterError::AlreadyRegistered);
            }
            Err(e) => return Err(internal(tenant, "store bot", &e)),
        };
        if !intent {
            ts.set_bot_status(BotStatus::IntentMissing)
                .await
                .map_err(|e| internal(tenant, "update bot status", &e))?;
            info.status = BotStatus::IntentMissing;
        }
        tracing::info!(
            tenant_id = %tenant,
            bot_user_id = %info.bot_user_id,
            message_content_intent = intent,
            released_guilds = released_guilds.len(),
            "bot registered"
        );
        Ok(RegisteredBot {
            info,
            message_content_intent: intent,
            released_guilds,
        })
    }

    /// Re-reads the application flags with the stored token ("Check again"
    /// in the console) and updates `intent_missing` accordingly. A token
    /// Discord now rejects marks the bot `invalid`.
    pub async fn recheck(&self, tenant: TenantId) -> Result<RegisteredBot, RegisterError> {
        let ts = self.store.tenant(tenant);
        let (Some(mut info), Some(token)) = (
            ts.bot()
                .await
                .map_err(|e| internal(tenant, "load bot", &e))?,
            ts.bot_token(&self.key)
                .await
                .map_err(|e| internal(tenant, "load bot token", &e))?,
        ) else {
            return Err(RegisterError::NotRegistered);
        };
        let app = match self.rest.current_application(token.expose()).await {
            Ok(app) => app,
            Err(RestError::Unauthorized) => {
                ts.set_bot_status(BotStatus::Invalid)
                    .await
                    .map_err(|e| internal(tenant, "update bot status", &e))?;
                return Err(RegisterError::TokenInvalid);
            }
            Err(e) => return Err(rest_error(e)),
        };
        let intent = has_message_content(app.flags);
        let status = match (info.status, intent) {
            (BotStatus::Invalid, _) => BotStatus::Invalid,
            (_, true) => BotStatus::Active,
            (_, false) => BotStatus::IntentMissing,
        };
        if status != info.status {
            ts.set_bot_status(status)
                .await
                .map_err(|e| internal(tenant, "update bot status", &e))?;
            info.status = status;
        }
        Ok(RegisteredBot {
            info,
            message_content_intent: intent,
            released_guilds: Vec::new(),
        })
    }
}

fn rest_error(e: RestError) -> RegisterError {
    match e {
        RestError::Unauthorized => RegisterError::TokenInvalid,
        RestError::NotFound | RestError::Unavailable => RegisterError::DiscordUnavailable,
    }
}

fn internal(tenant: TenantId, what: &str, e: &StoreError) -> RegisterError {
    tracing::error!(tenant_id = %tenant, error = %e, "{what} failed");
    RegisterError::Internal
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_have_console_keys() {
        assert_eq!(
            RegisterError::AlreadyRegistered.message_key(),
            "bot-error-token-taken"
        );
        assert_eq!(
            RegisterError::TokenInvalid.message_key(),
            "bot-error-token-invalid"
        );
        assert_eq!(
            rest_error(RestError::NotFound),
            RegisterError::DiscordUnavailable
        );
    }
}
