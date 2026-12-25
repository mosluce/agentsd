//! Multi-tenancy task 6.2: [`BotSupervisor`] on the real store
//! ([`StoreBotRegistry`]) with a fake Discord client: decrypted tokens reach
//! only the connector, close codes 4004 / 4014 are persisted as bot status,
//! and suspended tenants stay offline.

use std::sync::{Arc, Mutex};

use agents_channel_discord::{
    BotConnection, BotConnectionState, BotConnector, BotSession, BotSupervisor, CloseReason,
    EventSink, GatewayEvent, StoreBotRegistry, SupervisorEvent, SupervisorOptions,
};
use agents_core::TenantId;
use agents_store::{BotStatus, MasterKey, NewBot, SecretString, Store};

const TOKEN_A: &str = "QUFBQUFBQUFBQUFBQUFBQUFB.Gtoken.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const TOKEN_B: &str = "QkJCQkJCQkJCQkJCQkJCQkJC.Gtoken.bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct Noop;

impl BotConnection for Noop {
    fn shutdown(&self) {}
    fn update_commands(&self, _: Vec<String>, _: Vec<String>) {}
}

/// (tenant, token, allowed guilds, event sink) of every opened connection.
type Opened = (TenantId, String, Vec<String>, EventSink);

#[derive(Default)]
struct Recorder(Mutex<Vec<Opened>>);

impl Recorder {
    fn sink(&self, tenant: TenantId) -> EventSink {
        self.0
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|(t, ..)| *t == tenant)
            .map(|(.., s)| s.clone())
            .expect("connected")
    }
}

impl BotConnector for Recorder {
    fn connect(&self, s: BotSession) -> Box<dyn BotConnection> {
        self.0.lock().unwrap().push((
            s.tenant,
            s.token.expose().to_owned(),
            s.allowed_guilds,
            s.events,
        ));
        Box::new(Noop)
    }
}

fn key() -> MasterKey {
    MasterKey::from_bytes(&[3u8; 32]).unwrap()
}

fn bot(id: &str, token: &str) -> NewBot {
    NewBot {
        application_id: format!("app-{id}"),
        bot_user_id: id.into(),
        bot_name: format!("bot-{id}"),
        token: SecretString::new(token),
    }
}

#[tokio::test]
async fn store_backed_supervision() {
    let store = Store::open_in_memory().await.unwrap();
    let op = store.operator();
    let a = op.create_tenant("A", "1").await.unwrap().id;
    let b = op.create_tenant("B", "2").await.unwrap().id;
    let c = op.create_tenant("C (no bot)", "3").await.unwrap().id;
    let s = op.create_tenant("S (suspended)", "4").await.unwrap().id;
    store
        .tenant(a)
        .set_bot(&key(), &bot("10", TOKEN_A))
        .await
        .unwrap();
    store.tenant(a).allow_guild("700").await.unwrap();
    store
        .tenant(b)
        .set_bot(&key(), &bot("20", TOKEN_B))
        .await
        .unwrap();
    store
        .tenant(s)
        .set_bot(
            &key(),
            &bot(
                "40",
                "S-token-SSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSS",
            ),
        )
        .await
        .unwrap();
    op.suspend(s).await.unwrap();

    let connector = Arc::new(Recorder::default());
    let (sup, _task) = BotSupervisor::spawn(
        Arc::new(StoreBotRegistry::new(store.clone(), key())),
        connector.clone(),
        SupervisorOptions::default(),
    );
    sup.flush().await;

    {
        let opened = connector.0.lock().unwrap();
        let mut got: Vec<_> = opened
            .iter()
            .map(|(t, tok, g, _)| (*t, tok.clone(), g.clone()))
            .collect();
        got.sort_by_key(|(t, ..)| t.to_string());
        let mut want = vec![
            (a, TOKEN_A.to_owned(), vec!["700".to_owned()]),
            (b, TOKEN_B.to_owned(), vec![]),
        ];
        want.sort_by_key(|(t, ..)| t.to_string());
        assert_eq!(got, want, "decrypted tokens go to the connector only");
    }
    assert_eq!(sup.status(c).state, BotConnectionState::NotRegistered);
    assert_eq!(sup.status(s).state, BotConnectionState::Suspended);

    // 4004 for A, 4014 for B: persisted, not retried.
    connector
        .sink(a)
        .send(GatewayEvent::Closed(CloseReason::AuthenticationFailed));
    connector
        .sink(b)
        .send(GatewayEvent::Closed(CloseReason::DisallowedIntents));
    sup.flush().await;
    assert_eq!(
        store.tenant(a).bot().await.unwrap().unwrap().status,
        BotStatus::Invalid
    );
    assert_eq!(
        store.tenant(b).bot().await.unwrap().unwrap().status,
        BotStatus::IntentMissing
    );
    assert_eq!(sup.status(a).state, BotConnectionState::Invalid);
    assert_eq!(sup.status(b).state, BotConnectionState::IntentMissing);

    // Re-registering A's token (status back to active) reconnects it.
    store
        .tenant(a)
        .set_bot(&key(), &bot("10", TOKEN_A))
        .await
        .unwrap();
    sup.notify(SupervisorEvent::BotChanged(a));
    // Resuming S connects it.
    op.resume(s).await.unwrap();
    sup.notify(SupervisorEvent::Resumed(s));
    sup.flush().await;
    assert_eq!(sup.status(a).state, BotConnectionState::Connecting);
    assert_eq!(sup.status(s).state, BotConnectionState::Connecting);
    assert_eq!(connector.0.lock().unwrap().len(), 4);

    // Status views never carry the token.
    for t in [a, b, s] {
        let view = format!("{:?}", sup.status(t));
        assert!(!view.contains(TOKEN_A) && !view.contains(TOKEN_B), "{view}");
    }
    sup.stop().await;
}
