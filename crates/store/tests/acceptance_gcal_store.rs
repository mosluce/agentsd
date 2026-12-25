//! Blind acceptance (google-calendar-connector D4 / D7, spec "Calendar
//! 憑證不暴露給 Agent"): calendar credential and agent calendar storage,
//! through the public `agents-store` API (plus raw SQL only to inspect
//! what is persisted).

use std::path::Path;

use agents_core::agent::Effort;
use agents_core::sandbox::NetworkMode;
use agents_core::{AgentId, AgentKey, TenantId};
use agents_store::{
    AgentDefinition, AgentStore, MasterKey, SecretString, Store, StoreError, TenantStore,
};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};

const TOKEN_A: &str = "1//0gFAKE-calendar-refresh-token-AAAA-0123456789";
const TOKEN_A2: &str = "1//0gFAKE-calendar-refresh-token-REPLACED-9876543210";
const TOKEN_B: &str = "1//0gFAKE-calendar-refresh-token-BBBB-abcdefghij";

fn master(b: u8) -> MasterKey {
    MasterKey::from_bytes(&[b; 32]).unwrap()
}

fn secret(s: &str) -> SecretString {
    SecretString::new(s)
}

fn def(slug: &str) -> AgentDefinition {
    AgentDefinition {
        slug: AgentId::new(slug).unwrap(),
        name: format!("Agent {slug}"),
        model: "claude-test".into(),
        effort: Effort::default(),
        network: NetworkMode::default(),
        instructions: "x".into(),
        connectors: vec![],
        resources: None,
        disabled: false,
    }
}

async fn tenant(store: &Store, name: &str) -> TenantStore {
    let id: TenantId = store
        .operator()
        .create_tenant(name, "owner")
        .await
        .unwrap()
        .id;
    store.tenant(id)
}

async fn agent(ts: &TenantStore, slug: &str) -> (AgentKey, AgentStore) {
    let rec = ts.create_agent(def(slug)).await.unwrap();
    let a = ts.agent(rec.key).await.unwrap();
    (rec.key, a)
}

async fn file_store(dir: &Path) -> (Store, SqlitePool) {
    let path = dir.join("agents.db");
    let store = Store::open(&path).await.unwrap();
    let raw = SqlitePool::connect_with(SqliteConnectOptions::new().filename(&path))
        .await
        .unwrap();
    (store, raw)
}

#[tokio::test]
async fn credential_round_trip() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = tenant(&store, "A").await;
    let (_, a) = agent(&ts, "a1").await;
    let m = master(1);

    assert!(!a.has_calendar_credential().await.unwrap());
    assert!(a.calendar_credential(&m).await.unwrap().is_none());

    a.save_calendar_credential(&m, &secret(TOKEN_A))
        .await
        .unwrap();
    assert!(a.has_calendar_credential().await.unwrap());
    let c = a.calendar_credential(&m).await.unwrap().unwrap();
    assert_eq!(c.refresh_token.expose(), TOKEN_A);
    assert!(!format!("{c:?}").contains(TOKEN_A), "Debug leaks token");
}

#[tokio::test]
async fn save_overwrites_existing() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = tenant(&store, "A").await;
    let (_, a) = agent(&ts, "a1").await;
    let m = master(1);
    a.save_calendar_credential(&m, &secret(TOKEN_A))
        .await
        .unwrap();
    a.save_calendar_credential(&m, &secret(TOKEN_A2))
        .await
        .unwrap();
    let c = a.calendar_credential(&m).await.unwrap().unwrap();
    assert_eq!(c.refresh_token.expose(), TOKEN_A2);
}

#[tokio::test]
async fn wrong_master_key_is_a_crypto_error() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = tenant(&store, "A").await;
    let (_, a) = agent(&ts, "a1").await;
    a.save_calendar_credential(&master(1), &secret(TOKEN_A))
        .await
        .unwrap();
    let err = a.calendar_credential(&master(2)).await.unwrap_err();
    assert!(matches!(err, StoreError::Crypto(_)), "{err:?}");
}

#[tokio::test]
async fn delete_credential_semantics_and_keeps_calendar_row() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = tenant(&store, "A").await;
    let (_, a) = agent(&ts, "a1").await;
    let m = master(1);

    assert!(!a.delete_calendar_credential().await.unwrap());

    a.save_calendar_credential(&m, &secret(TOKEN_A))
        .await
        .unwrap();
    a.insert_agent_calendar("cal-123@group.calendar.google.com", "Agent a1")
        .await
        .unwrap();

    assert!(a.delete_calendar_credential().await.unwrap());
    assert!(!a.has_calendar_credential().await.unwrap());
    assert!(a.calendar_credential(&m).await.unwrap().is_none());
    assert!(!a.delete_calendar_credential().await.unwrap());

    let cal = a.default_calendar().await.unwrap().expect("calendar kept");
    assert_eq!(cal.calendar_id, "cal-123@group.calendar.google.com");
    assert_eq!(cal.summary, "Agent a1");

    // Re-authorizing reuses the kept calendar.
    a.save_calendar_credential(&m, &secret(TOKEN_A2))
        .await
        .unwrap();
    assert_eq!(
        a.default_calendar().await.unwrap().unwrap().calendar_id,
        "cal-123@group.calendar.google.com"
    );
}

#[tokio::test]
async fn agent_calendars_accumulate_with_first_as_default() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = tenant(&store, "A").await;
    let (_, a) = agent(&ts, "a1").await;

    assert!(a.default_calendar().await.unwrap().is_none());
    a.insert_agent_calendar("cal-1", "First").await.unwrap();
    let c = a.default_calendar().await.unwrap().unwrap();
    assert_eq!(
        (c.calendar_id.as_str(), c.summary.as_str()),
        ("cal-1", "First")
    );

    a.insert_agent_calendar("cal-2", "Second").await.unwrap();
    let c = a.default_calendar().await.unwrap().unwrap();
    assert_eq!(c.calendar_id, "cal-1");
    let all: Vec<_> = a
        .agent_calendars()
        .await
        .unwrap()
        .into_iter()
        .map(|c| (c.calendar_id, c.summary, c.is_default))
        .collect();
    assert_eq!(
        all,
        [
            ("cal-1".into(), "First".into(), true),
            ("cal-2".into(), "Second".into(), false)
        ]
    );
}

#[tokio::test]
async fn per_agent_isolation_within_a_tenant() {
    let store = Store::open_in_memory().await.unwrap();
    let ts = tenant(&store, "A").await;
    let (_, a) = agent(&ts, "a1").await;
    let (_, b) = agent(&ts, "a2").await;
    let m = master(1);

    a.save_calendar_credential(&m, &secret(TOKEN_A))
        .await
        .unwrap();
    a.insert_agent_calendar("cal-a", "A").await.unwrap();

    assert!(!b.has_calendar_credential().await.unwrap());
    assert!(b.calendar_credential(&m).await.unwrap().is_none());
    assert!(b.default_calendar().await.unwrap().is_none());
    assert!(!b.delete_calendar_credential().await.unwrap());

    b.save_calendar_credential(&m, &secret(TOKEN_B))
        .await
        .unwrap();
    b.insert_agent_calendar("cal-b", "B").await.unwrap();

    assert_eq!(
        a.calendar_credential(&m)
            .await
            .unwrap()
            .unwrap()
            .refresh_token
            .expose(),
        TOKEN_A
    );
    assert_eq!(
        a.default_calendar().await.unwrap().unwrap().calendar_id,
        "cal-a"
    );
    assert_eq!(
        b.calendar_credential(&m)
            .await
            .unwrap()
            .unwrap()
            .refresh_token
            .expose(),
        TOKEN_B
    );
    assert_eq!(
        b.default_calendar().await.unwrap().unwrap().calendar_id,
        "cal-b"
    );
}

#[tokio::test]
async fn per_tenant_isolation() {
    let store = Store::open_in_memory().await.unwrap();
    let t1 = tenant(&store, "T1").await;
    let t2 = tenant(&store, "T2").await;
    let (k1, a1) = agent(&t1, "same").await;
    let (_, a2) = agent(&t2, "same").await;
    let m = master(1);

    a1.save_calendar_credential(&m, &secret(TOKEN_A))
        .await
        .unwrap();
    a1.insert_agent_calendar("cal-t1", "T1").await.unwrap();

    assert!(!a2.has_calendar_credential().await.unwrap());
    assert!(a2.calendar_credential(&m).await.unwrap().is_none());
    assert!(a2.default_calendar().await.unwrap().is_none());

    // Tenant 2 cannot even address tenant 1's agent key.
    assert!(matches!(
        t2.agent(k1).await.unwrap_err(),
        StoreError::NotFound(_)
    ));
}

#[tokio::test]
async fn ciphertext_does_not_contain_plaintext() {
    let dir = tempfile::tempdir().unwrap();
    let (store, raw) = file_store(dir.path()).await;
    let ts = tenant(&store, "A").await;
    let (_, a) = agent(&ts, "a1").await;
    let m = master(1);
    a.save_calendar_credential(&m, &secret(TOKEN_A))
        .await
        .unwrap();

    let blob: Vec<u8> =
        sqlx::query_scalar("SELECT encrypted_refresh_token FROM calendar_credentials")
            .fetch_one(&raw)
            .await
            .unwrap();
    assert!(!blob.is_empty());
    assert!(
        !blob.windows(TOKEN_A.len()).any(|w| w == TOKEN_A.as_bytes()),
        "plaintext in column"
    );

    // Nor anywhere in the database files (main, WAL).
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let p = entry.unwrap().path();
        if p.is_file() {
            let bytes = std::fs::read(&p).unwrap();
            assert!(
                !bytes
                    .windows(TOKEN_A.len())
                    .any(|w| w == TOKEN_A.as_bytes()),
                "plaintext token found in {p:?}"
            );
        }
    }
}

#[tokio::test]
async fn master_key_rotation_keeps_credential_decryptable() {
    // The store exposes no bulk-rotation helper; rotation is decrypt with
    // the old key and save with the new one, per agent.
    let store = Store::open_in_memory().await.unwrap();
    let ts = tenant(&store, "A").await;
    let (_, a) = agent(&ts, "a1").await;
    let (old, new) = (master(1), master(2));

    a.save_calendar_credential(&old, &secret(TOKEN_A))
        .await
        .unwrap();
    a.insert_agent_calendar("cal-1", "S").await.unwrap();

    let cur = a.calendar_credential(&old).await.unwrap().unwrap();
    a.save_calendar_credential(&new, &cur.refresh_token)
        .await
        .unwrap();

    let c = a.calendar_credential(&new).await.unwrap().unwrap();
    assert_eq!(c.refresh_token.expose(), TOKEN_A);
    assert!(a.calendar_credential(&old).await.is_err());
    assert_eq!(
        a.default_calendar().await.unwrap().unwrap().calendar_id,
        "cal-1"
    );
}

#[tokio::test]
async fn deleting_agent_removes_both_rows() {
    let dir = tempfile::tempdir().unwrap();
    let (store, raw) = file_store(dir.path()).await;
    let ts = tenant(&store, "A").await;
    let (k1, a1) = agent(&ts, "a1").await;
    let (_, a2) = agent(&ts, "a2").await;
    let m = master(1);
    for (a, tok, cal) in [(&a1, TOKEN_A, "cal-1"), (&a2, TOKEN_B, "cal-2")] {
        a.save_calendar_credential(&m, &secret(tok)).await.unwrap();
        a.insert_agent_calendar(cal, "S").await.unwrap();
    }

    assert!(ts.delete_agent(k1).await.unwrap());

    let creds: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM calendar_credentials")
        .fetch_one(&raw)
        .await
        .unwrap();
    let cals: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_calendars")
        .fetch_one(&raw)
        .await
        .unwrap();
    assert_eq!((creds, cals), (1, 1), "only the other agent's rows remain");
    assert!(a2.has_calendar_credential().await.unwrap());
}
