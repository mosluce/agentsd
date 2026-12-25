//! Bot status `intent_missing` (migration 0006, multi-tenancy D13).

use agents_store::{BotStatus, MasterKey, NewBot, SecretString, Store};

fn master() -> MasterKey {
    MasterKey::from_bytes(&[7u8; 32]).unwrap()
}

fn bot() -> NewBot {
    NewBot {
        application_id: "app-1".into(),
        bot_user_id: "111".into(),
        bot_name: "helper".into(),
        token: SecretString::new("MTIzNDU2Nzg5.TOKEN-A.abcdefghijklmnopqrstuvwxyz0123"),
    }
}

#[tokio::test]
async fn intent_missing_round_trips_and_re_registration_resets_it() {
    let store = Store::open_in_memory().await.unwrap();
    let tenant = store.operator().create_tenant("acme", "42").await.unwrap();
    let ts = store.tenant(tenant.id);
    let key = master();
    ts.set_bot(&key, &bot()).await.unwrap();

    assert!(ts.set_bot_status(BotStatus::IntentMissing).await.unwrap());
    assert_eq!(
        ts.bot().await.unwrap().unwrap().status,
        BotStatus::IntentMissing
    );
    assert_eq!(BotStatus::IntentMissing.as_str(), "intent_missing");

    // Registering (or replacing) the token starts over as active, and the
    // token is still readable after the table rebuild.
    ts.set_bot(&key, &bot()).await.unwrap();
    assert_eq!(ts.bot().await.unwrap().unwrap().status, BotStatus::Active);
    assert!(ts.bot_token(&key).await.unwrap().is_some());

    // bot_user_id stays unique across tenants after the rebuild.
    let other = store.operator().create_tenant("other", "43").await.unwrap();
    assert!(store.tenant(other.id).set_bot(&key, &bot()).await.is_err());
}
