//! Blind acceptance tests for the inbound event queue (inbound-ingress-split
//! design D2, D3, D10; inbound-ingress spec "每個事件最多處理一次",
//! "同一聊天室依序處理", "事件內容保留期").
//!
//! Written from the public signatures and doc comments of
//! [`agents_store::InboundEventStore`] and [`Store::open_existing`] only.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use agents_store::{
    InboundOutcome, InboundSource, NewInboundEvent, REQUIRED_MIGRATION, Store, StoreError,
};
use chrono::{DateTime, Duration, TimeZone, Utc};

fn t(secs: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(1_800_000_000 + secs, 0).unwrap()
}

fn ev(id: &str, chat: &str) -> NewInboundEvent {
    NewInboundEvent {
        id: id.to_owned(),
        source: if id.starts_with("line:") {
            InboundSource::Line
        } else {
            InboundSource::Discord
        },
        kind: "message".to_owned(),
        connection: "shared".to_owned(),
        chat_key: chat.to_owned(),
        event_ts_ms: 1_000,
        payload_v: 1,
        payload: format!("{{\"id\":\"{id}\",\"text\":\"secret\"}}"),
    }
}

const LEASE: i64 = 60;

fn lease() -> Duration {
    Duration::seconds(LEASE)
}

/// Inserting the same id twice: the second is not new, and the existing row
/// is untouched, also after it finished.
#[tokio::test]
async fn dedup_by_id_in_any_state() {
    let store = Store::open_in_memory().await.unwrap();
    let q = store.inbound_events();
    let e = ev("discord:msg:1", "c:A");
    assert!(q.insert_new(&e, t(0)).await.unwrap());
    let mut other = ev("discord:msg:1", "c:B");
    other.payload = "changed".to_owned();
    assert!(!q.insert_new(&other, t(1)).await.unwrap());

    let c = q.claim_next("w1", lease(), t(2)).await.unwrap().unwrap();
    assert_eq!(c.id, "discord:msg:1");
    // The second insert did not overwrite the first.
    assert_eq!(c.chat_key, "c:A");
    assert_eq!(c.payload, e.payload);
    assert_eq!(c.received_at, t(0));
    assert_eq!(c.source, InboundSource::Discord);
    assert_eq!(c.kind, "message");
    assert_eq!(c.connection, "shared");
    assert_eq!(c.event_ts_ms, 1_000);
    assert_eq!(c.payload_v, 1);

    // While claimed: still a duplicate.
    assert!(!q.insert_new(&e, t(3)).await.unwrap());
    assert!(
        q.finish(&c.id, "w1", InboundOutcome::Done, t(4))
            .await
            .unwrap()
    );
    // After finishing: still a duplicate, and never claimable again.
    assert!(!q.insert_new(&e, t(5)).await.unwrap());
    assert!(q.claim_next("w1", lease(), t(6)).await.unwrap().is_none());
}

/// Debug of a claimed event must not include the payload.
#[tokio::test]
async fn claimed_debug_hides_payload() {
    let store = Store::open_in_memory().await.unwrap();
    let q = store.inbound_events();
    q.insert_new(&ev("discord:msg:1", "c:A"), t(0))
        .await
        .unwrap();
    let c = q.claim_next("w1", lease(), t(1)).await.unwrap().unwrap();
    assert!(!format!("{c:?}").contains("secret"));
}

/// A claimed event blocks its chat; other chats proceed; finishing unblocks
/// the next event of the chat, in order.
#[tokio::test]
async fn per_chat_order_and_exclusivity() {
    let store = Store::open_in_memory().await.unwrap();
    let q = store.inbound_events();
    q.insert_new(&ev("discord:msg:a1", "c:A"), t(0))
        .await
        .unwrap();
    q.insert_new(&ev("discord:msg:a2", "c:A"), t(1))
        .await
        .unwrap();
    q.insert_new(&ev("discord:msg:b1", "c:B"), t(2))
        .await
        .unwrap();

    let a1 = q.claim_next("w1", lease(), t(10)).await.unwrap().unwrap();
    assert_eq!(a1.id, "discord:msg:a1");
    let b1 = q.claim_next("w2", lease(), t(10)).await.unwrap().unwrap();
    assert_eq!(b1.id, "discord:msg:b1", "A2 must wait for A1");
    // Both chats busy: nothing claimable.
    assert!(q.claim_next("w3", lease(), t(10)).await.unwrap().is_none());

    assert!(
        q.finish(&a1.id, "w1", InboundOutcome::Done, t(11))
            .await
            .unwrap()
    );
    let a2 = q.claim_next("w3", lease(), t(12)).await.unwrap().unwrap();
    assert_eq!(a2.id, "discord:msg:a2");
    // The Skipped outcome also ends the event.
    assert!(
        q.finish(&a2.id, "w3", InboundOutcome::Skipped, t(13))
            .await
            .unwrap()
    );
    assert!(
        q.finish(&b1.id, "w2", InboundOutcome::Done, t(13))
            .await
            .unwrap()
    );
    assert!(q.claim_next("w1", lease(), t(14)).await.unwrap().is_none());
}

/// The oldest by received_at is claimed first regardless of insert order;
/// ties break by event_ts_ms, then by insertion order (the order the
/// ingress saved them in; the inbound-ingress spec orders a chat's events by
/// arrival, and one LINE webhook can carry events with equal timestamps).
#[tokio::test]
async fn claims_oldest_received_first() {
    let store = Store::open_in_memory().await.unwrap();
    let q = store.inbound_events();
    q.insert_new(&ev("discord:msg:late", "c:A"), t(50))
        .await
        .unwrap();
    q.insert_new(&ev("discord:msg:early", "c:A"), t(10))
        .await
        .unwrap();
    // Tie on received_at: event_ts_ms decides.
    let mut x = ev("discord:msg:x", "c:B");
    x.event_ts_ms = 9;
    let mut y = ev("discord:msg:y", "c:B");
    y.event_ts_ms = 5;
    q.insert_new(&x, t(20)).await.unwrap();
    q.insert_new(&y, t(20)).await.unwrap();
    // Tie on both: the one saved first wins, not the smaller id.
    q.insert_new(&ev("discord:msg:q2", "c:C"), t(30))
        .await
        .unwrap();
    q.insert_new(&ev("discord:msg:q1", "c:C"), t(30))
        .await
        .unwrap();

    let mut order = Vec::new();
    while let Some(c) = q.claim_next("w", lease(), t(100)).await.unwrap() {
        order.push(c.id.clone());
        assert!(
            q.finish(&c.id, "w", InboundOutcome::Done, t(100))
                .await
                .unwrap()
        );
    }
    assert_eq!(
        order,
        vec![
            "discord:msg:early",
            "discord:msg:y",
            "discord:msg:x",
            "discord:msg:q2",
            "discord:msg:q1",
            "discord:msg:late",
        ]
    );
}

/// Only the claiming worker can finish; finishing twice fails.
#[tokio::test]
async fn finish_only_by_claiming_worker() {
    let store = Store::open_in_memory().await.unwrap();
    let q = store.inbound_events();
    q.insert_new(&ev("discord:msg:1", "c:A"), t(0))
        .await
        .unwrap();
    q.insert_new(&ev("discord:msg:2", "c:A"), t(1))
        .await
        .unwrap();
    // Not claimed at all.
    assert!(
        !q.finish("discord:msg:1", "w1", InboundOutcome::Done, t(2))
            .await
            .unwrap()
    );
    // Unknown id.
    assert!(
        !q.finish("discord:msg:nope", "w1", InboundOutcome::Done, t(2))
            .await
            .unwrap()
    );
    let c = q.claim_next("w1", lease(), t(3)).await.unwrap().unwrap();
    assert_eq!(c.id, "discord:msg:1");
    assert!(
        !q.finish(&c.id, "w2", InboundOutcome::Done, t(4))
            .await
            .unwrap()
    );
    // The wrong worker's attempt changed nothing: the chat is still blocked.
    assert!(q.claim_next("w2", lease(), t(4)).await.unwrap().is_none());
    assert!(
        q.finish(&c.id, "w1", InboundOutcome::Done, t(5))
            .await
            .unwrap()
    );
    assert!(
        !q.finish(&c.id, "w1", InboundOutcome::Done, t(6))
            .await
            .unwrap()
    );
    let next = q.claim_next("w2", lease(), t(7)).await.unwrap().unwrap();
    assert_eq!(next.id, "discord:msg:2");
}

/// An expired lease: the event is skipped (never handled again), its id is
/// returned, and the chat unblocks.
#[tokio::test]
async fn lease_expiry_skips_and_unblocks_chat() {
    let store = Store::open_in_memory().await.unwrap();
    let q = store.inbound_events();
    let a1 = ev("discord:msg:a1", "c:A");
    q.insert_new(&a1, t(0)).await.unwrap();
    q.insert_new(&ev("discord:msg:a2", "c:A"), t(1))
        .await
        .unwrap();
    let c = q.claim_next("w1", lease(), t(10)).await.unwrap().unwrap();
    assert_eq!(c.id, a1.id);

    // Lease still running: nothing expires, chat still blocked.
    assert!(q.expire_leases(t(10 + LEASE - 1)).await.unwrap().is_empty());
    assert!(
        q.claim_next("w2", lease(), t(10 + LEASE - 1))
            .await
            .unwrap()
            .is_none()
    );

    let expired = q.expire_leases(t(10 + LEASE + 1)).await.unwrap();
    assert_eq!(expired, vec![a1.id.clone()]);
    // Idempotent.
    assert!(q.expire_leases(t(10 + LEASE + 2)).await.unwrap().is_empty());
    // The late worker cannot finish it any more.
    assert!(
        !q.finish(&a1.id, "w1", InboundOutcome::Done, t(80))
            .await
            .unwrap()
    );
    // The chat unblocks with A2; A1 is never claimable again.
    let next = q.claim_next("w2", lease(), t(81)).await.unwrap().unwrap();
    assert_eq!(next.id, "discord:msg:a2");
    assert!(
        q.finish(&next.id, "w2", InboundOutcome::Done, t(82))
            .await
            .unwrap()
    );
    assert!(q.claim_next("w2", lease(), t(83)).await.unwrap().is_none());
    assert!(!q.insert_new(&a1, t(84)).await.unwrap());
}

/// Renewing keeps a claim alive; renewals of events the worker does not
/// hold are ignored.
#[tokio::test]
async fn renew_leases_prevents_expiry() {
    let store = Store::open_in_memory().await.unwrap();
    let q = store.inbound_events();
    q.insert_new(&ev("discord:msg:a1", "c:A"), t(0))
        .await
        .unwrap();
    q.insert_new(&ev("discord:msg:b1", "c:B"), t(0))
        .await
        .unwrap();
    let a = q.claim_next("w1", lease(), t(10)).await.unwrap().unwrap();
    let b = q.claim_next("w2", lease(), t(10)).await.unwrap().unwrap();

    let ids = vec![a.id.clone(), b.id.clone(), "discord:msg:unknown".to_owned()];
    // w1 renews only its own event.
    assert_eq!(q.renew_leases(&ids, "w1", t(500)).await.unwrap(), 1);
    // A worker that holds nothing renews nothing.
    assert_eq!(q.renew_leases(&ids, "w9", t(900)).await.unwrap(), 0);
    assert_eq!(q.renew_leases(&[], "w1", t(900)).await.unwrap(), 0);

    let expired = q.expire_leases(t(200)).await.unwrap();
    assert_eq!(
        expired,
        vec![b.id.clone()],
        "only w2's unrenewed lease ends"
    );
    assert!(
        q.finish(&a.id, "w1", InboundOutcome::Done, t(201))
            .await
            .unwrap()
    );
    // Renewing a finished event does nothing.
    assert_eq!(q.renew_leases(&ids, "w1", t(900)).await.unwrap(), 0);
}

/// skip_older_than skips pending events received strictly before the
/// cutoff (optionally only one id prefix) and reports counts and times.
#[tokio::test]
async fn skip_older_than_with_and_without_prefix() {
    let store = Store::open_in_memory().await.unwrap();
    let q = store.inbound_events();
    q.insert_new(&ev("discord:ix:1", "c:A"), t(0))
        .await
        .unwrap();
    q.insert_new(&ev("discord:msg:1", "c:B"), t(5))
        .await
        .unwrap();
    q.insert_new(&ev("discord:ix:2", "c:C"), t(10))
        .await
        .unwrap();
    // Exactly at the cutoff: not strictly before, kept.
    q.insert_new(&ev("discord:ix:3", "c:D"), t(20))
        .await
        .unwrap();
    q.insert_new(&ev("line:4", "c:E"), t(30)).await.unwrap();

    // With prefix: only the interactions before t(20).
    let s = q
        .skip_older_than(t(20), Some("discord:ix:"), t(100))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(s.count, 2);
    assert_eq!(s.oldest_received_at, t(0));
    assert_eq!(s.newest_received_at, t(10));
    // Nothing left matching.
    assert!(
        q.skip_older_than(t(20), Some("discord:ix:"), t(101))
            .await
            .unwrap()
            .is_none()
    );

    // Without prefix: the remaining message before t(20).
    let s = q
        .skip_older_than(t(20), None, t(102))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(s.count, 1);
    assert_eq!(s.oldest_received_at, t(5));
    assert_eq!(s.newest_received_at, t(5));

    // The newer ones remain claimable, the skipped ones never are.
    let mut left = HashSet::new();
    while let Some(c) = q.claim_next("w", lease(), t(200)).await.unwrap() {
        left.insert(c.id.clone());
        q.finish(&c.id, "w", InboundOutcome::Done, t(200))
            .await
            .unwrap();
    }
    assert_eq!(
        left,
        HashSet::from(["discord:ix:3".to_owned(), "line:4".to_owned()])
    );
    // Skipped ids still dedupe.
    assert!(
        !q.insert_new(&ev("discord:ix:1", "c:A"), t(300))
            .await
            .unwrap()
    );
}

/// skip_older_than does not touch claimed events.
#[tokio::test]
async fn skip_older_than_leaves_claimed() {
    let store = Store::open_in_memory().await.unwrap();
    let q = store.inbound_events();
    q.insert_new(&ev("discord:msg:1", "c:A"), t(0))
        .await
        .unwrap();
    let c = q.claim_next("w", lease(), t(1)).await.unwrap().unwrap();
    assert!(
        q.skip_older_than(t(50), None, t(2))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        q.finish(&c.id, "w", InboundOutcome::Done, t(3))
            .await
            .unwrap()
    );
}

/// prune deletes finished rows that finished before the retention and
/// unfinished rows received before it; everything else stays.
#[tokio::test]
async fn prune_deletes_only_old_rows() {
    let store = Store::open_in_memory().await.unwrap();
    let q = store.inbound_events();
    let now = Utc::now();
    let days = |d: i64| now - Duration::days(d);

    // Received and finished long ago -> deleted (finished).
    q.insert_new(&ev("e:old-done", "c:1"), days(10))
        .await
        .unwrap();
    let c = q.claim_next("w", lease(), days(10)).await.unwrap().unwrap();
    assert_eq!(c.id, "e:old-done");
    assert!(
        q.finish(&c.id, "w", InboundOutcome::Done, days(9))
            .await
            .unwrap()
    );
    // Skipped long ago -> deleted (finished).
    q.insert_new(&ev("e:old-skip", "c:2"), days(10))
        .await
        .unwrap();
    let s = q
        .skip_older_than(days(9), None, days(9))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(s.count, 1);
    // Received long ago but finished just now -> kept.
    q.insert_new(&ev("e:old-recent-done", "c:3"), days(10))
        .await
        .unwrap();
    let c = q.claim_next("w", lease(), now).await.unwrap().unwrap();
    assert_eq!(c.id, "e:old-recent-done");
    assert!(
        q.finish(&c.id, "w", InboundOutcome::Done, now)
            .await
            .unwrap()
    );
    // Two old events left claimed -> deleted (expired_unfinished).
    q.insert_new(&ev("e:old-claimed-1", "c:4"), days(8))
        .await
        .unwrap();
    q.insert_new(&ev("e:old-claimed-2", "c:5"), days(8))
        .await
        .unwrap();
    for want in ["e:old-claimed-1", "e:old-claimed-2"] {
        let c = q
            .claim_next("w", Duration::days(30), now)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(c.id, want);
    }
    // An old pending event -> deleted (expired_unfinished).
    q.insert_new(&ev("e:old-pending", "c:6"), days(8))
        .await
        .unwrap();
    // A recent pending event -> kept.
    q.insert_new(&ev("e:new-pending", "c:7"), days(1))
        .await
        .unwrap();

    let pruned = q.prune(Duration::days(7)).await.unwrap();
    assert_eq!(pruned.finished, 2, "{pruned:?}");
    assert_eq!(pruned.expired_unfinished, 3, "{pruned:?}");

    // Deleted ids are new again; kept ones still dedupe.
    for gone in [
        "e:old-done",
        "e:old-skip",
        "e:old-claimed-1",
        "e:old-claimed-2",
        "e:old-pending",
    ] {
        assert!(
            q.insert_new(&ev(gone, "c:x"), now).await.unwrap(),
            "{gone} should be deleted"
        );
    }
    for kept in ["e:old-recent-done", "e:new-pending"] {
        assert!(
            !q.insert_new(&ev(kept, "c:x"), now).await.unwrap(),
            "{kept} should be kept"
        );
    }
    // Nothing more to prune.
    let again = q.prune(Duration::days(7)).await.unwrap();
    assert_eq!(again.finished, 0);
    assert_eq!(again.expired_unfinished, 0);
}

/// Two handles on one file (as two processes would have) claiming
/// concurrently never get the same event nor two events of one chat, and
/// each chat is handled in order.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_claimers_on_one_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agents.db");
    let s1 = Store::open(&path).await.unwrap();
    let s2 = Store::open_existing(&path).await.unwrap();

    const CHATS: usize = 5;
    const PER_CHAT: usize = 12;
    let mut expected: HashMap<String, Vec<String>> = HashMap::new();
    let base = Utc::now() - Duration::minutes(5);
    for i in 0..PER_CHAT {
        for c in 0..CHATS {
            let id = format!("discord:msg:{c}-{i:03}");
            let chat = format!("chat:{c}");
            let at = base + Duration::milliseconds((i * CHATS + c) as i64 * 10);
            assert!(
                s1.inbound_events()
                    .insert_new(&ev(&id, &chat), at)
                    .await
                    .unwrap()
            );
            expected.entry(chat).or_default().push(id);
        }
    }

    let in_flight: Arc<Mutex<HashSet<String>>> = Arc::default();
    let handled: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let mut tasks = Vec::new();
    for (n, store) in [s1.clone(), s2.clone(), s1.clone(), s2.clone()]
        .into_iter()
        .enumerate()
    {
        let in_flight = in_flight.clone();
        let handled = handled.clone();
        tasks.push(tokio::spawn(async move {
            let worker = format!("w{n}");
            let q = store.inbound_events();
            let mut idle = 0;
            while idle < 50 {
                let Some(c) = q
                    .claim_next(&worker, Duration::minutes(5), Utc::now())
                    .await
                    .unwrap()
                else {
                    idle += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
                    continue;
                };
                idle = 0;
                assert!(
                    in_flight.lock().unwrap().insert(c.chat_key.clone()),
                    "two claims of one chat"
                );
                handled
                    .lock()
                    .unwrap()
                    .push((c.chat_key.clone(), c.id.clone()));
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                in_flight.lock().unwrap().remove(&c.chat_key);
                assert!(
                    q.finish(&c.id, &worker, InboundOutcome::Done, Utc::now())
                        .await
                        .unwrap()
                );
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    let handled = handled.lock().unwrap().clone();
    assert_eq!(handled.len(), CHATS * PER_CHAT);
    let ids: HashSet<_> = handled.iter().map(|(_, id)| id.clone()).collect();
    assert_eq!(ids.len(), CHATS * PER_CHAT, "an event was claimed twice");
    let mut got: HashMap<String, Vec<String>> = HashMap::new();
    for (chat, id) in handled {
        got.entry(chat).or_default().push(id);
    }
    assert_eq!(got, expected, "per-chat order");
}

/// open_existing works on a migrated file.
#[tokio::test]
async fn open_existing_on_migrated_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agents.db");
    drop(Store::open(&path).await.unwrap());
    let store = Store::open_existing(&path).await.unwrap();
    let q = store.inbound_events();
    assert!(
        q.insert_new(&ev("line:1", "line:group:g"), t(0))
            .await
            .unwrap()
    );
    let c = q.claim_next("w", lease(), t(1)).await.unwrap().unwrap();
    assert_eq!(c.source, InboundSource::Line);
}

/// open_existing does not create a missing file.
#[tokio::test]
async fn open_existing_does_not_create_missing_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing.db");
    assert!(Store::open_existing(&path).await.is_err());
    assert!(!path.exists());
}

/// open_existing on a database without migrations: SchemaTooOld, and the
/// attempt does not migrate it.
#[tokio::test]
async fn open_existing_on_unmigrated_file() {
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bare.db");
    let pool = SqlitePoolOptions::new()
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true),
        )
        .await
        .unwrap();
    sqlx::query("CREATE TABLE unrelated (x INTEGER)")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    match Store::open_existing(&path).await {
        Err(StoreError::SchemaTooOld { found, required }) => {
            assert!(found < REQUIRED_MIGRATION);
            assert_eq!(required, REQUIRED_MIGRATION);
        }
        Err(other) => panic!("expected SchemaTooOld, got {other:?}"),
        Ok(_) => panic!("expected SchemaTooOld, got Ok"),
    }
    assert!(matches!(
        Store::open_existing(&path).await,
        Err(StoreError::SchemaTooOld { .. })
    ));
    // Once the worker migrated it, it opens.
    drop(Store::open(&path).await.unwrap());
    Store::open_existing(&path).await.unwrap();
}
