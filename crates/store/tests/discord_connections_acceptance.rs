//! Blind acceptance tests for the Discord gateway connection state
//! (inbound-ingress-split design D8; inbound-ingress spec "console 顯示的
//! 連線狀態"). Written from the public signatures and doc comments of
//! [`agents_store::DiscordConnectionStore`] only.

use agents_core::TenantId;
use agents_store::{ConnectionGuild, ConnectionStatus, SHARED_CONNECTION, Store, own_connection};
use chrono::{DateTime, TimeZone, Utc};

fn t(secs: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(1_800_000_000 + secs, 0).unwrap()
}

fn guild(id: &str, name: &str) -> ConnectionGuild {
    ConnectionGuild {
        id: id.to_owned(),
        name: name.to_owned(),
    }
}

#[test]
fn connection_key_formats() {
    assert_eq!(SHARED_CONNECTION, "shared");
    let tenant = TenantId::from_u128(0x1234);
    let key = own_connection(tenant);
    assert_eq!(key, format!("own:{tenant}"));
    assert_eq!(key, "own:00000000-0000-0000-0000-000000001234");
    assert_eq!(
        key.strip_prefix("own:")
            .unwrap()
            .parse::<TenantId>()
            .unwrap(),
        tenant
    );
    assert_ne!(own_connection(TenantId::from_u128(1)), key);
}

#[test]
fn status_round_trips() {
    for s in [
        ConnectionStatus::Connecting,
        ConnectionStatus::Connected,
        ConnectionStatus::Invalid,
        ConnectionStatus::IntentMissing,
        ConnectionStatus::Suspended,
        ConnectionStatus::Offline,
    ] {
        assert_eq!(ConnectionStatus::parse(s.as_str()), Some(s));
    }
    assert_eq!(ConnectionStatus::parse("bogus"), None);
}

#[tokio::test]
async fn upsert_get_list_heartbeat_remove() {
    let store = Store::open_in_memory().await.unwrap();
    let dc = store.discord_connections();
    let own = own_connection(TenantId::from_u128(7));

    assert!(dc.get(SHARED_CONNECTION).await.unwrap().is_none());
    assert!(dc.list().await.unwrap().is_empty());

    let guilds = vec![guild("1", "One"), guild("2", "Two \"quoted\" 中文")];
    dc.upsert(
        SHARED_CONNECTION,
        ConnectionStatus::Connected,
        &guilds,
        t(0),
    )
    .await
    .unwrap();
    dc.upsert(&own, ConnectionStatus::Connecting, &[], t(1))
        .await
        .unwrap();

    let shared = dc.get(SHARED_CONNECTION).await.unwrap().unwrap();
    assert_eq!(shared.connection, SHARED_CONNECTION);
    assert_eq!(shared.status, ConnectionStatus::Connected);
    assert_eq!(shared.guilds, guilds);
    assert_eq!(shared.updated_at, t(0));

    let mut all = dc.list().await.unwrap();
    all.sort_by(|a, b| a.connection.cmp(&b.connection));
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].connection, own);
    assert_eq!(all[0].status, ConnectionStatus::Connecting);
    assert!(all[0].guilds.is_empty());
    assert_eq!(all[0].updated_at, t(1));
    assert_eq!(all[1], shared);

    // Upsert replaces status, guilds and time.
    dc.upsert(
        &own,
        ConnectionStatus::IntentMissing,
        &[guild("9", "Nine")],
        t(5),
    )
    .await
    .unwrap();
    let o = dc.get(&own).await.unwrap().unwrap();
    assert_eq!(o.status, ConnectionStatus::IntentMissing);
    assert_eq!(o.guilds, vec![guild("9", "Nine")]);
    assert_eq!(o.updated_at, t(5));

    // Heartbeat refreshes only updated_at of the listed rows; unknown ones
    // are ignored (not created).
    dc.heartbeat(
        &[SHARED_CONNECTION.to_owned(), "own:unknown".to_owned()],
        t(60),
    )
    .await
    .unwrap();
    let shared2 = dc.get(SHARED_CONNECTION).await.unwrap().unwrap();
    assert_eq!(shared2.updated_at, t(60));
    assert_eq!(shared2.status, ConnectionStatus::Connected);
    assert_eq!(shared2.guilds, guilds);
    assert_eq!(dc.get(&own).await.unwrap().unwrap().updated_at, t(5));
    assert!(dc.get("own:unknown").await.unwrap().is_none());
    dc.heartbeat(&[], t(70)).await.unwrap();
    assert_eq!(dc.list().await.unwrap().len(), 2);

    // Remove deletes one row; removing again is fine.
    dc.remove(&own).await.unwrap();
    assert!(dc.get(&own).await.unwrap().is_none());
    dc.remove(&own).await.unwrap();
    let rest = dc.list().await.unwrap();
    assert_eq!(rest.len(), 1);
    assert_eq!(rest[0].connection, SHARED_CONNECTION);
}
