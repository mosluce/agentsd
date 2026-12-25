//! Outbound messages of a `shared` mode tenant through the platform shared
//! bot (shared-discord-bot design D7), confined to that tenant.
//!
//! The shared bot is in every claimed guild, so a tenant's leftover channel
//! id (for example a binding or schedule from its `own` mode days, in a
//! guild that another tenant has claimed since) would otherwise let its
//! replies or scheduled results land in another tenant's server.
//! [`SharedTenantApi`] therefore checks, before any channel operation, that
//! the channel is a direct message channel or lies in a guild the
//! [`TenantResolver`] maps to this tenant. Anything else fails with an
//! error and nothing is sent.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use agents_core::TenantId;
use agents_core::channel::ChannelError;
use async_trait::async_trait;

use crate::api::{ChannelPlacement, DiscordApi};
use crate::proposals::ProposalCard;
use crate::resolver::TenantResolver;

/// Entries kept by [`ChannelGuilds`] before it starts over.
const MAX_CHANNELS: usize = 10_000;

/// Which guild each channel belongs to (`None`: a direct message channel),
/// as learned from Discord. A channel never moves between guilds, so
/// entries do not expire; the map is cleared when it grows too large.
#[derive(Debug, Default)]
pub struct ChannelGuilds(Mutex<HashMap<String, Option<String>>>);

impl ChannelGuilds {
    pub fn new() -> Self {
        Self::default()
    }

    fn get(&self, channel: &str) -> Option<Option<String>> {
        self.0.lock().expect("channel lock").get(channel).cloned()
    }

    fn put(&self, channel: &str, guild: Option<String>) {
        let mut map = self.0.lock().expect("channel lock");
        if map.len() >= MAX_CHANNELS {
            map.clear();
        }
        map.insert(channel.to_owned(), guild);
    }
}

/// The shared bot's [`DiscordApi`] for one `shared` mode tenant.
pub struct SharedTenantApi {
    inner: Arc<dyn DiscordApi>,
    tenant: TenantId,
    resolver: Arc<dyn TenantResolver>,
    channels: Arc<ChannelGuilds>,
}

impl SharedTenantApi {
    pub fn new(
        inner: Arc<dyn DiscordApi>,
        tenant: TenantId,
        resolver: Arc<dyn TenantResolver>,
        channels: Arc<ChannelGuilds>,
    ) -> Self {
        Self {
            inner,
            tenant,
            resolver,
            channels,
        }
    }

    async fn guild_of(&self, channel_id: &str) -> Result<Option<String>, ChannelError> {
        if let Some(known) = self.channels.get(channel_id) {
            return Ok(known);
        }
        let guild = self.inner.channel_guild(channel_id).await?;
        self.channels.put(channel_id, guild.clone());
        Ok(guild)
    }

    /// Fails unless `channel_id` is a DM channel or in one of the tenant's
    /// served guilds. Returns the channel's guild.
    async fn check(&self, channel_id: &str) -> Result<Option<String>, ChannelError> {
        let guild = self.guild_of(channel_id).await?;
        if let Some(g) = &guild
            && self.resolver.guild_tenant(g).await != Some(self.tenant)
        {
            tracing::warn!(
                tenant_id = %self.tenant,
                guild_id = %g,
                "refusing an outbound message of a shared-bot workspace outside its servers"
            );
            return Err(ChannelError::Other(
                "this channel is not in a server linked to this workspace".into(),
            ));
        }
        Ok(guild)
    }
}

#[async_trait]
impl DiscordApi for SharedTenantApi {
    async fn placement(&self, channel_id: &str) -> Result<ChannelPlacement, ChannelError> {
        self.check(channel_id).await?;
        self.inner.placement(channel_id).await
    }

    async fn create_thread_from_message(
        &self,
        channel_id: &str,
        message_id: &str,
        name: &str,
    ) -> Result<String, ChannelError> {
        let guild = self.check(channel_id).await?;
        let thread = self
            .inner
            .create_thread_from_message(channel_id, message_id, name)
            .await?;
        self.channels.put(&thread, guild);
        Ok(thread)
    }

    async fn create_thread(&self, channel_id: &str, name: &str) -> Result<String, ChannelError> {
        let guild = self.check(channel_id).await?;
        let thread = self.inner.create_thread(channel_id, name).await?;
        self.channels.put(&thread, guild);
        Ok(thread)
    }

    async fn send_message(&self, channel_id: &str, content: &str) -> Result<(), ChannelError> {
        self.check(channel_id).await?;
        self.inner.send_message(channel_id, content).await
    }

    async fn reply(
        &self,
        channel_id: &str,
        message_id: &str,
        content: &str,
    ) -> Result<(), ChannelError> {
        self.check(channel_id).await?;
        self.inner.reply(channel_id, message_id, content).await
    }

    async fn broadcast_typing(&self, channel_id: &str) -> Result<(), ChannelError> {
        self.check(channel_id).await?;
        self.inner.broadcast_typing(channel_id).await
    }

    async fn open_dm(&self, user_id: &str) -> Result<String, ChannelError> {
        let channel = self.inner.open_dm(user_id).await?;
        self.channels.put(&channel, None);
        Ok(channel)
    }

    async fn send_card(
        &self,
        channel_id: &str,
        card: &ProposalCard,
    ) -> Result<String, ChannelError> {
        self.check(channel_id).await?;
        self.inner.send_card(channel_id, card).await
    }

    async fn edit_card(
        &self,
        channel_id: &str,
        message_id: &str,
        card: &ProposalCard,
    ) -> Result<(), ChannelError> {
        self.check(channel_id).await?;
        self.inner.edit_card(channel_id, message_id, card).await
    }

    async fn create_reaction(
        &self,
        channel_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> Result<(), ChannelError> {
        self.check(channel_id).await?;
        self.inner
            .create_reaction(channel_id, message_id, emoji)
            .await
    }

    async fn delete_own_reaction(
        &self,
        channel_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> Result<(), ChannelError> {
        self.check(channel_id).await?;
        self.inner
            .delete_own_reaction(channel_id, message_id, emoji)
            .await
    }

    async fn send_message_id(
        &self,
        channel_id: &str,
        content: &str,
    ) -> Result<String, ChannelError> {
        self.check(channel_id).await?;
        self.inner.send_message_id(channel_id, content).await
    }

    async fn edit_message(
        &self,
        channel_id: &str,
        message_id: &str,
        content: &str,
    ) -> Result<(), ChannelError> {
        self.check(channel_id).await?;
        self.inner
            .edit_message(channel_id, message_id, content)
            .await
    }

    async fn delete_message(&self, channel_id: &str, message_id: &str) -> Result<(), ChannelError> {
        self.check(channel_id).await?;
        self.inner.delete_message(channel_id, message_id).await
    }

    async fn channel_guild(&self, channel_id: &str) -> Result<Option<String>, ChannelError> {
        self.guild_of(channel_id).await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::resolver::StaticResolver;

    /// Channels `c-<guild>` are in `<guild>`; `dm-*` are DM channels.
    #[derive(Default)]
    struct Api {
        sent: Mutex<Vec<String>>,
        lookups: AtomicUsize,
    }

    #[async_trait]
    impl DiscordApi for Api {
        async fn placement(&self, _: &str) -> Result<ChannelPlacement, ChannelError> {
            Ok(ChannelPlacement::Main)
        }
        async fn create_thread_from_message(
            &self,
            c: &str,
            _: &str,
            _: &str,
        ) -> Result<String, ChannelError> {
            Ok(format!("{c}-t"))
        }
        async fn create_thread(&self, c: &str, _: &str) -> Result<String, ChannelError> {
            Ok(format!("{c}-t"))
        }
        async fn send_message(&self, c: &str, _: &str) -> Result<(), ChannelError> {
            self.sent.lock().unwrap().push(c.to_owned());
            Ok(())
        }
        async fn reply(&self, c: &str, _: &str, _: &str) -> Result<(), ChannelError> {
            self.sent.lock().unwrap().push(c.to_owned());
            Ok(())
        }
        async fn broadcast_typing(&self, _: &str) -> Result<(), ChannelError> {
            Ok(())
        }
        async fn open_dm(&self, user: &str) -> Result<String, ChannelError> {
            Ok(format!("dm-{user}"))
        }
        async fn channel_guild(&self, c: &str) -> Result<Option<String>, ChannelError> {
            self.lookups.fetch_add(1, Ordering::SeqCst);
            Ok(c.strip_prefix("c-")
                .map(|g| g.trim_end_matches("-t").to_owned()))
        }
    }

    #[tokio::test]
    async fn only_dm_channels_and_the_tenants_own_guilds_are_reachable() {
        let (a, b) = (TenantId::random(), TenantId::random());
        let resolver = Arc::new(
            StaticResolver::new()
                .with_guild("ga", a)
                .with_guild("gb", b),
        );
        let inner = Arc::new(Api::default());
        let api = SharedTenantApi::new(inner.clone(), a, resolver, Arc::new(ChannelGuilds::new()));

        api.send_message("c-ga", "hi").await.unwrap();
        let dm = api.open_dm("42").await.unwrap();
        api.send_message(&dm, "hi").await.unwrap();
        // Another tenant's guild and an unclaimed guild are refused.
        assert!(api.send_message("c-gb", "x").await.is_err());
        assert!(api.reply("c-gx", "m", "x").await.is_err());
        assert!(api.create_thread("c-gb", "t").await.is_err());
        assert_eq!(*inner.sent.lock().unwrap(), vec!["c-ga", "dm-42"]);

        // A thread created in an allowed channel is known without a lookup;
        // the DM channel was never looked up either.
        let thread = api.create_thread("c-ga", "t").await.unwrap();
        let before = inner.lookups.load(Ordering::SeqCst);
        api.send_message(&thread, "in thread").await.unwrap();
        api.send_message("c-ga", "again").await.unwrap();
        assert_eq!(inner.lookups.load(Ordering::SeqCst), before);
    }

    #[tokio::test]
    async fn lookup_failures_send_nothing() {
        struct NoLookup;
        #[async_trait]
        impl DiscordApi for NoLookup {
            async fn placement(&self, _: &str) -> Result<ChannelPlacement, ChannelError> {
                Ok(ChannelPlacement::Main)
            }
            async fn create_thread_from_message(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<String, ChannelError> {
                unreachable!()
            }
            async fn create_thread(&self, _: &str, _: &str) -> Result<String, ChannelError> {
                unreachable!()
            }
            async fn send_message(&self, _: &str, _: &str) -> Result<(), ChannelError> {
                panic!("must not send")
            }
            async fn reply(&self, _: &str, _: &str, _: &str) -> Result<(), ChannelError> {
                panic!("must not send")
            }
            async fn broadcast_typing(&self, _: &str) -> Result<(), ChannelError> {
                panic!("must not send")
            }
        }
        let t = TenantId::random();
        let api = SharedTenantApi::new(
            Arc::new(NoLookup),
            t,
            Arc::new(StaticResolver::new().with_guild("g", t)),
            Arc::new(ChannelGuilds::new()),
        );
        assert!(api.send_message("1", "x").await.is_err());
        assert!(api.broadcast_typing("1").await.is_err());
    }
}
