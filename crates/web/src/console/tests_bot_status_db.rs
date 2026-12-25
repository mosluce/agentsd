//! inbound-ingress-split 6.5: the console's bot state and guilds come from
//! what the ingress reported to `discord_connections`
//! ([`StoreBotStatus`]); a report older than a minute shows as unknown,
//! never connected. The shared bot leaves refused guilds through a
//! [`SharedGuildLeaver`].

use agents_store::{ConnectionGuild, ConnectionStatus, SHARED_CONNECTION, own_connection};
use tokio::sync::mpsc;

use super::*;

const G1: &str = "300000000000000001";
const CALLBACK: &str = "/console/discord/install/callback";

fn en() -> Tr {
    Tr::new(Lang::En)
}

/// The rendered status badge with `tone` (`ok`, `bad`, `idle`, ...) and
/// the label of `key`.
fn badge(tone: &str, key: &str) -> String {
    format!("status--{tone}\">{}</span>", esc(&en().t(key)))
}

impl Harness {
    /// Switches the console to the database-backed bot state.
    fn use_store_status(
        &self,
        shared: Option<u32>,
        leaver: Option<Arc<dyn SharedGuildLeaver>>,
    ) -> Arc<StoreBotStatus> {
        let mut source = StoreBotStatus::new(self.store.clone(), self.clock.clone(), shared);
        if let Some(l) = leaver {
            source = source.with_leaver(l);
        }
        let source = Arc::new(source);
        *self.bots.3.lock().unwrap() = Some(source.clone());
        source
    }

    /// The ingress reports `connection` now (harness clock).
    async fn report(&self, connection: &str, status: ConnectionStatus, guilds: &[(&str, &str)]) {
        let guilds: Vec<ConnectionGuild> = guilds
            .iter()
            .map(|(id, name)| ConnectionGuild {
                id: (*id).into(),
                name: (*name).into(),
            })
            .collect();
        self.store
            .discord_connections()
            .upsert(connection, status, &guilds, self.clock.now())
            .await
            .unwrap();
    }
}

/// A workspace with a registered own bot, signed in as its owner.
async fn own_bot() -> (Harness, Browser, TenantId) {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    let token = bot_token("k9Qx");
    h.discord_bot(&token, "130192837465019283", "acme-helper", true);
    let csrf = b.get(&format!("/console/w/{ws}/bot")).await.csrf();
    let resp = b
        .post(&format!("/console/w/{ws}/bot"), &csrf, &[("token", &token)])
        .await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    (h, b, ws)
}

#[tokio::test]
async fn own_bot_state_and_guilds_come_from_the_ingress_report() {
    let (h, mut b, ws) = own_bot().await;
    let status = h.use_store_status(None, None);
    let conn = own_connection(ws);

    h.report(&conn, ConnectionStatus::Connected, &[(G1, "Acme HQ")])
        .await;
    status.refresh().await.unwrap();
    let page = b.get(&format!("/console/w/{ws}/bot")).await;
    assert!(
        page.body.contains(&badge("ok", "bot-status-connected")),
        "{}",
        page.body
    );
    // The guild list is the reported one.
    let servers = b.get(&format!("/console/w/{ws}/servers")).await;
    assert!(servers.body.contains("Acme HQ"), "{}", servers.body);

    h.report(&conn, ConnectionStatus::Invalid, &[]).await;
    status.refresh().await.unwrap();
    let page = b.get(&format!("/console/w/{ws}/bot")).await;
    assert!(
        page.body.contains(&badge("bad", "bot-status-invalid")),
        "{}",
        page.body
    );
    assert!(has(&page.body, &en().t("alert-bot-invalid-title")));
}

#[tokio::test]
async fn a_stale_report_shows_unknown_never_connected() {
    let (h, mut b, ws) = own_bot().await;
    let status = h.use_store_status(None, None);
    h.report(&own_connection(ws), ConnectionStatus::Connected, &[])
        .await;
    status.refresh().await.unwrap();
    // The ingress stopped two minutes ago.
    h.clock.advance(Duration::seconds(120));
    let connected = badge("ok", "bot-status-connected");
    let unknown = badge("idle", "bot-status-unknown");
    for path in ["/bot", "", "/setup"] {
        let page = b.get(&format!("/console/w/{ws}{path}")).await;
        assert!(page.body.contains(&unknown), "{path}: {}", page.body);
        assert!(!page.body.contains(&connected), "{path}");
    }
    let list = b.get("/console/workspaces").await;
    assert!(list.body.contains(&unknown), "{}", list.body);
    // A fresh heartbeat: connected again.
    h.store
        .discord_connections()
        .heartbeat(&[own_connection(ws)], h.clock.now())
        .await
        .unwrap();
    status.refresh().await.unwrap();
    let page = b.get(&format!("/console/w/{ws}/bot")).await;
    assert!(page.body.contains(&connected), "{}", page.body);
}

#[tokio::test]
async fn an_unregistered_bot_shows_not_registered_not_unknown() {
    let h = Harness::new().await;
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    h.use_store_status(None, None).refresh().await.unwrap();
    let page = b.get(&format!("/console/w/{ws}/bot")).await;
    assert!(
        page.body.contains(&badge("idle", "bot-status-none")),
        "{}",
        page.body
    );
}

/// Records the guilds the shared bot was asked to leave.
struct Leaver(mpsc::UnboundedSender<String>);

#[async_trait]
impl SharedGuildLeaver for Leaver {
    async fn leave_if_unclaimed(&self, guild_id: &str) {
        let _ = self.0.send(guild_id.to_owned());
    }
}

#[tokio::test]
async fn a_refused_install_leaves_through_the_leaver() {
    let h = Harness::build_with(
        None,
        true,
        false,
        agents_core::config::RateLimitsConfig::default(),
        false,
    )
    .await;
    let (tx, mut left) = mpsc::unbounded_channel();
    let status = h.use_store_status(Some(90), Some(Arc::new(Leaver(tx))));
    h.report(SHARED_CONNECTION, ConnectionStatus::Connected, &[])
        .await;
    status.refresh().await.unwrap();
    let ws = h.workspace("Acme", OWNER).await;
    let mut b = h.signed_in(OWNER, "Mei").await;
    // Another workspace owns the guild.
    let other = h.workspace("Rival", OTHER).await;
    h.store
        .tenant(other)
        .claim_guild(G1, "Shared HQ", OTHER, 1000, 20)
        .await
        .unwrap();

    let resp = b.get(&format!("/console/w/{ws}/discord/install")).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    assert!(resp.location().starts_with(DISCORD_AUTHORIZE_URL));
    let url = url::Url::parse(resp.location()).unwrap();
    let state = url
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .into_owned();
    let code = format!("install-{}", security::random_token());
    h.discord
        .installs
        .lock()
        .unwrap()
        .insert(code.clone(), (G1.into(), "Shared HQ".into()));
    let q = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("code", &code)
        .append_pair("state", &state)
        .append_pair("guild_id", G1)
        .append_pair("permissions", "309237746752")
        .finish();
    let resp = b.get(&format!("{CALLBACK}?{q}")).await;
    assert_eq!(resp.status, StatusCode::SEE_OTHER, "{}", resp.body);
    let got = tokio::time::timeout(std::time::Duration::from_secs(5), left.recv())
        .await
        .expect("leaver called");
    assert_eq!(got.as_deref(), Some(G1));
}

#[tokio::test]
async fn the_shared_bot_connection_is_unknown_when_stale() {
    let h = Harness::build_with(
        None,
        true,
        false,
        agents_core::config::RateLimitsConfig::default(),
        false,
    )
    .await;
    let status = h.use_store_status(Some(90), None);
    let ws = h.workspace("Acme", OWNER).await;
    h.store
        .tenant(ws)
        .claim_guild(G1, "Acme HQ", OWNER, 1000, 20)
        .await
        .unwrap();
    let mut b = h.signed_in(OWNER, "Mei").await;
    h.report(
        SHARED_CONNECTION,
        ConnectionStatus::Connected,
        &[(G1, "Acme HQ")],
    )
    .await;
    status.refresh().await.unwrap();
    let connected = badge("ok", "bot-status-connected");
    let unknown = badge("idle", "bot-status-unknown");
    let page = b.get(&format!("/console/w/{ws}/bot")).await;
    assert!(page.body.contains(&connected), "{}", page.body);
    h.clock.advance(Duration::seconds(STALE_AFTER_SECS + 1));
    let page = b.get(&format!("/console/w/{ws}/bot")).await;
    assert!(page.body.contains(&unknown), "{}", page.body);
    assert!(!page.body.contains(&connected));
}
