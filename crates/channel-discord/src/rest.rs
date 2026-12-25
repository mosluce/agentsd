//! A few Discord REST calls made with a bot token outside a gateway
//! connection: token validation ([`crate::BotRegistrar`]), the shared bot's
//! start-up check (shared-discord-bot design D8) and the operator CLI's
//! guild listing and leaving.
//!
//! The token is only ever put in the `Authorization` header: it never
//! appears in errors, logs or return values.

use std::time::Duration;

use async_trait::async_trait;
use reqwest::StatusCode;
use serde::Deserialize;

use agents_store::SecretString;

/// Discord REST API base URL.
pub const DISCORD_API_BASE: &str = "https://discord.com/api/v10";
/// Application flag: Message Content Intent enabled (verified apps).
pub const GATEWAY_MESSAGE_CONTENT: u64 = 1 << 18;
/// Application flag: Message Content Intent enabled (unverified apps, < 100
/// servers).
pub const GATEWAY_MESSAGE_CONTENT_LIMITED: u64 = 1 << 19;

/// Whether application `flags` include the Message Content Intent.
pub fn has_message_content(flags: u64) -> bool {
    flags & (GATEWAY_MESSAGE_CONTENT | GATEWAY_MESSAGE_CONTENT_LIMITED) != 0
}

/// Why a REST call failed. Never carries the token.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RestError {
    /// 401 / 403: Discord rejected the token.
    #[error("Discord rejected the bot token")]
    Unauthorized,
    /// 404: the resource (e.g. the guild) does not exist for this bot.
    #[error("not found")]
    NotFound,
    /// Network error, unexpected status or response.
    #[error("cannot reach Discord")]
    Unavailable,
}

/// The token's user (`GET /users/@me`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CurrentUser {
    pub id: String,
    pub username: String,
    #[serde(default)]
    pub bot: bool,
}

/// The token's application (`GET /applications/@me`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CurrentApplication {
    pub id: String,
    #[serde(default)]
    pub flags: u64,
}

impl CurrentApplication {
    pub fn message_content_intent(&self) -> bool {
        has_message_content(self.flags)
    }
}

/// A guild the bot is in (`GET /users/@me/guilds`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PartialGuild {
    pub id: String,
    #[serde(default)]
    pub name: String,
}

/// Page size of `GET /users/@me/guilds` (Discord's maximum).
const GUILD_PAGE: usize = 200;

/// Discord REST client for bot-token calls.
#[derive(Debug, Clone)]
pub struct DiscordRest {
    http: reqwest::Client,
    api_base: String,
}

impl Default for DiscordRest {
    fn default() -> Self {
        Self::new()
    }
}

impl DiscordRest {
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_default();
        Self {
            http,
            api_base: DISCORD_API_BASE.to_owned(),
        }
    }

    /// Uses another API base URL (tests: a local mock server).
    pub fn with_api_base(mut self, base: impl Into<String>) -> Self {
        self.api_base = base.into().trim_end_matches('/').to_owned();
        self
    }

    pub async fn current_user(&self, token: &str) -> Result<CurrentUser, RestError> {
        self.get(token, "users/@me").await
    }

    pub async fn current_application(&self, token: &str) -> Result<CurrentApplication, RestError> {
        self.get(token, "applications/@me").await
    }

    /// Every guild the bot is in (all pages).
    pub async fn guilds(&self, token: &str) -> Result<Vec<PartialGuild>, RestError> {
        let mut out: Vec<PartialGuild> = Vec::new();
        loop {
            let mut path = format!("users/@me/guilds?limit={GUILD_PAGE}");
            if let Some(last) = out.last() {
                path.push_str("&after=");
                path.push_str(&last.id);
            }
            let page: Vec<PartialGuild> = self.get(token, &path).await?;
            let n = page.len();
            out.extend(page);
            if n < GUILD_PAGE {
                return Ok(out);
            }
        }
    }

    /// Makes the bot leave `guild_id` (`DELETE /users/@me/guilds/{id}`).
    /// [`RestError::NotFound`] when the bot is not in it.
    pub async fn leave_guild(&self, token: &str, guild_id: &str) -> Result<(), RestError> {
        if guild_id.is_empty() || !guild_id.bytes().all(|b| b.is_ascii_digit()) {
            return Err(RestError::NotFound);
        }
        let url = format!("{}/users/@me/guilds/{guild_id}", self.api_base);
        let response = self
            .http
            .delete(&url)
            .header(reqwest::header::AUTHORIZATION, format!("Bot {token}"))
            .send()
            .await
            .map_err(|e| {
                tracing::warn!(error = %e.without_url(), "Discord API request failed");
                RestError::Unavailable
            })?;
        status_error(response.status(), "users/@me/guilds/{id}").map_or(Ok(()), Err)
    }

    async fn get<T: for<'de> Deserialize<'de>>(
        &self,
        token: &str,
        path: &str,
    ) -> Result<T, RestError> {
        let url = format!("{}/{path}", self.api_base);
        let response = self
            .http
            .get(&url)
            .header(reqwest::header::AUTHORIZATION, format!("Bot {token}"))
            .send()
            .await
            .map_err(|e| {
                tracing::warn!(path, error = %e.without_url(), "Discord API request failed");
                RestError::Unavailable
            })?;
        if let Some(e) = status_error(response.status(), path) {
            return Err(e);
        }
        response.json::<T>().await.map_err(|e| {
            tracing::warn!(path, error = %e.without_url(), "unexpected Discord API response");
            RestError::Unavailable
        })
    }
}

fn status_error(status: StatusCode, path: &str) -> Option<RestError> {
    match status {
        s if s.is_success() => None,
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Some(RestError::Unauthorized),
        StatusCode::NOT_FOUND => Some(RestError::NotFound),
        s => {
            tracing::warn!(path, status = %s, "Discord API error");
            Some(RestError::Unavailable)
        }
    }
}

/// Reads the application a bot token belongs to (the shared bot's start-up
/// check, design D8). [`DiscordRest`] in production, a fake in tests.
#[async_trait]
pub trait BotApplications: Send + Sync {
    async fn current_application(
        &self,
        token: &SecretString,
    ) -> Result<CurrentApplication, RestError>;
}

#[async_trait]
impl BotApplications for DiscordRest {
    async fn current_application(
        &self,
        token: &SecretString,
    ) -> Result<CurrentApplication, RestError> {
        DiscordRest::current_application(self, token.expose()).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_content_flags() {
        assert!(has_message_content(GATEWAY_MESSAGE_CONTENT));
        assert!(has_message_content(GATEWAY_MESSAGE_CONTENT_LIMITED | 1));
        assert!(!has_message_content(0));
        assert!(!has_message_content(1 << 17 | 1 << 20));
    }

    #[tokio::test]
    async fn leaving_rejects_non_snowflake_ids_without_a_request() {
        let rest = DiscordRest::new().with_api_base("http://127.0.0.1:1");
        assert_eq!(
            rest.leave_guild("t", "../applications/@me").await,
            Err(RestError::NotFound)
        );
    }
}
