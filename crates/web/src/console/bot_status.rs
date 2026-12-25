//! Bot connection state from the database (inbound-ingress-split D8).
//!
//! The Discord bot connections run in the ingress, which reports every
//! connection's state and guilds to `discord_connections` and refreshes
//! the rows with a heartbeat. [`StoreBotStatus`] is the console's
//! [`BotStatusSource`] over that table: it keeps a snapshot of the rows,
//! refreshed every [`REFRESH_INTERVAL`] by [`StoreBotStatus::run`] (the
//! console reads the state synchronously). A row whose heartbeat is older
//! than [`STALE_AFTER_SECS`], or that says `offline`, shows as unknown,
//! never as connected.
//!
//! Making the shared bot leave a guild goes through a
//! [`SharedGuildLeaver`] (the worker's REST client of the shared bot), not
//! through the ingress.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use agents_channel_discord::{BotConnectionState, BotGuild, BotStatusView};
use agents_core::TenantId;
use agents_store::{
    ConnectionStatus, DiscordConnection, SHARED_CONNECTION, Store, StoreError, own_connection,
};
use async_trait::async_trait;
use tokio::time::MissedTickBehavior;

use super::{BotStatusSource, Clock, SharedBotStatus};

/// A row whose heartbeat is older than this many seconds shows as unknown.
pub const STALE_AFTER_SECS: i64 = 60;
/// How often the snapshot of `discord_connections` is refreshed.
pub const REFRESH_INTERVAL: Duration = Duration::from_secs(2);

/// Makes the platform shared bot leave a guild unless a tenant claimed it
/// (an install whose claim was refused, shared-discord-bot D4). Backed by
/// the shared bot's REST client.
#[async_trait]
pub trait SharedGuildLeaver: Send + Sync {
    async fn leave_if_unclaimed(&self, guild_id: &str);
}

/// The console's [`BotStatusSource`] over `discord_connections`.
pub struct StoreBotStatus {
    store: Store,
    clock: Arc<dyn Clock>,
    /// `[shared_bot] max_guilds` when the platform runs a shared bot.
    shared_max_guilds: Option<u32>,
    leaver: Option<Arc<dyn SharedGuildLeaver>>,
    rows: RwLock<HashMap<String, DiscordConnection>>,
}

impl StoreBotStatus {
    /// `shared_max_guilds`: `Some([shared_bot] max_guilds)` when a shared
    /// bot is configured, else `None` (the console shows no shared mode).
    /// The snapshot is empty until the first [`StoreBotStatus::refresh`].
    pub fn new(store: Store, clock: Arc<dyn Clock>, shared_max_guilds: Option<u32>) -> Self {
        Self {
            store,
            clock,
            shared_max_guilds,
            leaver: None,
            rows: RwLock::new(HashMap::new()),
        }
    }

    /// Where [`BotStatusSource::leave_if_unclaimed`] goes.
    pub fn with_leaver(mut self, leaver: Arc<dyn SharedGuildLeaver>) -> Self {
        self.leaver = Some(leaver);
        self
    }

    /// Re-reads `discord_connections` into the snapshot.
    pub async fn refresh(&self) -> Result<(), StoreError> {
        let rows = self.store.discord_connections().list().await?;
        let rows = rows
            .into_iter()
            .map(|r| (r.connection.clone(), r))
            .collect();
        *self.rows.write().expect("rows lock") = rows;
        Ok(())
    }

    /// Refreshes every [`REFRESH_INTERVAL`] until `shutdown` resolves.
    pub async fn run(self: Arc<Self>, shutdown: impl Future<Output = ()>) {
        self.run_every(REFRESH_INTERVAL, shutdown).await;
    }

    /// [`StoreBotStatus::run`] with a custom period (tests).
    pub async fn run_every(self: Arc<Self>, period: Duration, shutdown: impl Future<Output = ()>) {
        let mut interval = tokio::time::interval(period);
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                () = &mut shutdown => return,
                _ = interval.tick() => {
                    if let Err(e) = self.refresh().await {
                        tracing::warn!(error = %e, "cannot read discord connection states; retrying");
                    }
                }
            }
        }
    }

    fn row(&self, connection: &str) -> Option<DiscordConnection> {
        self.rows
            .read()
            .expect("rows lock")
            .get(connection)
            .cloned()
    }

    /// Whether `row` no longer tells the live state: missing, `offline`
    /// (the ingress stopped) or without a recent heartbeat.
    fn unknown(&self, row: Option<&DiscordConnection>) -> bool {
        row.is_none_or(|r| {
            r.status == ConnectionStatus::Offline
                || self.clock.now() - r.updated_at > chrono::Duration::seconds(STALE_AFTER_SECS)
        })
    }
}

/// The console view of a reported row (state and guilds; the database has
/// no close reason nor connection time).
fn view(row: &DiscordConnection) -> BotStatusView {
    BotStatusView {
        state: match row.status {
            ConnectionStatus::Connected => BotConnectionState::Connected,
            ConnectionStatus::Invalid => BotConnectionState::Invalid,
            ConnectionStatus::IntentMissing => BotConnectionState::IntentMissing,
            ConnectionStatus::Suspended => BotConnectionState::Suspended,
            // Offline shows as unknown (see `unknown`).
            ConnectionStatus::Connecting | ConnectionStatus::Offline => {
                BotConnectionState::Connecting
            }
        },
        guilds: row
            .guilds
            .iter()
            .map(|g| BotGuild {
                id: g.id.clone(),
                name: g.name.clone(),
            })
            .collect(),
        last_close: None,
        connected_at: None,
    }
}

fn empty_view(state: BotConnectionState) -> BotStatusView {
    BotStatusView {
        state,
        guilds: Vec::new(),
        last_close: None,
        connected_at: None,
    }
}

impl BotStatusSource for StoreBotStatus {
    fn status(&self, tenant: TenantId) -> BotStatusView {
        self.row(&own_connection(tenant)).map_or_else(
            || empty_view(BotConnectionState::NotRegistered),
            |r| view(&r),
        )
    }

    fn status_unknown(&self, tenant: TenantId) -> bool {
        self.unknown(self.row(&own_connection(tenant)).as_ref())
    }

    fn shared(&self) -> Option<SharedBotStatus> {
        let max_guilds = self.shared_max_guilds?;
        let row = self.row(SHARED_CONNECTION);
        Some(SharedBotStatus {
            view: row
                .as_ref()
                .map_or_else(|| empty_view(BotConnectionState::Connecting), view),
            max_guilds,
            unknown: self.unknown(row.as_ref()),
        })
    }

    fn leave_if_unclaimed(&self, guild_id: &str) {
        let Some(leaver) = self.leaver.clone() else {
            tracing::warn!(guild = %guild_id, "no shared bot client: cannot leave the guild");
            return;
        };
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(guild = %guild_id, "no runtime: cannot leave the guild");
            return;
        };
        let guild = guild_id.to_owned();
        rt.spawn(async move { leaver.leave_if_unclaimed(&guild).await });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use agents_store::ConnectionGuild;
    use chrono::{DateTime, SubsecRound, Utc};

    use super::*;

    struct FixedClock(Mutex<DateTime<Utc>>);

    impl Clock for FixedClock {
        fn now(&self) -> DateTime<Utc> {
            *self.0.lock().unwrap()
        }
    }

    struct Rig {
        store: Store,
        clock: Arc<FixedClock>,
        tenant: TenantId,
    }

    impl Rig {
        async fn new() -> Self {
            Self {
                store: Store::open_in_memory().await.unwrap(),
                // Whole seconds, as the store keeps them.
                clock: Arc::new(FixedClock(Mutex::new(Utc::now().trunc_subsecs(0)))),
                tenant: TenantId::random(),
            }
        }

        fn source(&self, shared: Option<u32>) -> StoreBotStatus {
            StoreBotStatus::new(self.store.clone(), self.clock.clone(), shared)
        }

        async fn report(
            &self,
            connection: &str,
            status: ConnectionStatus,
            guilds: &[(&str, &str)],
        ) {
            let guilds: Vec<ConnectionGuild> = guilds
                .iter()
                .map(|(id, name)| ConnectionGuild {
                    id: (*id).into(),
                    name: (*name).into(),
                })
                .collect();
            let at = self.clock.now();
            self.store
                .discord_connections()
                .upsert(connection, status, &guilds, at)
                .await
                .unwrap();
        }

        fn advance(&self, secs: i64) {
            *self.clock.0.lock().unwrap() += chrono::Duration::seconds(secs);
        }
    }

    #[tokio::test]
    async fn a_connected_row_shows_connected_with_its_guilds() {
        let r = Rig::new().await;
        r.report(
            &own_connection(r.tenant),
            ConnectionStatus::Connected,
            &[("1", "Acme HQ")],
        )
        .await;
        let s = r.source(None);
        s.refresh().await.unwrap();
        let v = s.status(r.tenant);
        assert_eq!(v.state, BotConnectionState::Connected);
        assert_eq!(
            v.guilds,
            [BotGuild {
                id: "1".into(),
                name: "Acme HQ".into()
            }]
        );
        assert!(!s.status_unknown(r.tenant));
        assert!(s.shared().is_none(), "no shared bot configured");
    }

    #[tokio::test]
    async fn an_invalid_row_shows_invalid() {
        let r = Rig::new().await;
        r.report(&own_connection(r.tenant), ConnectionStatus::Invalid, &[])
            .await;
        let s = r.source(None);
        s.refresh().await.unwrap();
        assert_eq!(s.status(r.tenant).state, BotConnectionState::Invalid);
        assert!(!s.status_unknown(r.tenant));
    }

    #[tokio::test]
    async fn a_stale_or_offline_row_is_unknown() {
        let r = Rig::new().await;
        r.report(&own_connection(r.tenant), ConnectionStatus::Connected, &[])
            .await;
        let s = r.source(None);
        s.refresh().await.unwrap();
        r.advance(STALE_AFTER_SECS);
        assert!(!s.status_unknown(r.tenant), "exactly at the limit");
        r.advance(1);
        assert!(s.status_unknown(r.tenant));
        // A fresh heartbeat makes it known again.
        r.store
            .discord_connections()
            .heartbeat(&[own_connection(r.tenant)], r.clock.now())
            .await
            .unwrap();
        s.refresh().await.unwrap();
        assert!(!s.status_unknown(r.tenant));
        r.report(&own_connection(r.tenant), ConnectionStatus::Offline, &[])
            .await;
        s.refresh().await.unwrap();
        assert!(s.status_unknown(r.tenant));
    }

    #[tokio::test]
    async fn a_missing_row_is_not_registered_and_unknown() {
        let r = Rig::new().await;
        let s = r.source(None);
        s.refresh().await.unwrap();
        assert_eq!(s.status(r.tenant).state, BotConnectionState::NotRegistered);
        assert!(s.status_unknown(r.tenant));
    }

    #[tokio::test]
    async fn the_shared_bot_comes_from_its_row() {
        let r = Rig::new().await;
        let s = r.source(Some(90));
        s.refresh().await.unwrap();
        let before = s.shared().unwrap();
        assert!(before.unknown, "not reported yet");
        assert!(before.enabled());
        r.report(
            SHARED_CONNECTION,
            ConnectionStatus::Connected,
            &[("7", "Guild Seven")],
        )
        .await;
        s.refresh().await.unwrap();
        let shared = s.shared().unwrap();
        assert!(!shared.unknown);
        assert_eq!(shared.max_guilds, 90);
        assert_eq!(shared.view.state, BotConnectionState::Connected);
        assert_eq!(shared.view.guilds.len(), 1);
        r.advance(STALE_AFTER_SECS + 1);
        assert!(s.shared().unwrap().unknown);
    }

    #[tokio::test]
    async fn the_snapshot_follows_the_table_while_running() {
        let r = Rig::new().await;
        let s = Arc::new(r.source(None));
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(s.clone().run_every(Duration::from_millis(20), async {
            let _ = rx.await;
        }));
        r.report(&own_connection(r.tenant), ConnectionStatus::Connected, &[])
            .await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while s.status(r.tenant).state != BotConnectionState::Connected {
            assert!(tokio::time::Instant::now() < deadline, "refreshed");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tx.send(()).unwrap();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn leave_if_unclaimed_goes_to_the_leaver() {
        struct Leaver(tokio::sync::mpsc::UnboundedSender<String>);

        #[async_trait]
        impl SharedGuildLeaver for Leaver {
            async fn leave_if_unclaimed(&self, guild_id: &str) {
                self.0.send(guild_id.to_owned()).unwrap();
            }
        }

        let r = Rig::new().await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let s = r.source(Some(10)).with_leaver(Arc::new(Leaver(tx)));
        s.leave_if_unclaimed("42");
        let got = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap();
        assert_eq!(got.as_deref(), Some("42"));
    }
}
