//! Blind acceptance tests for the durable LINE webhook event records
//! (line-durable-webhook-events, design D1; line-channel spec "webhook 簽章
//! 驗證" de-duplication across restarts, "LINE 事件保存的資料").
//!
//! Written from the spec, the table shape (D1) and the public signatures of
//! [`agents_store::LineEventStore`] only.

use agents_store::{NewLineEvent, Store};
use chrono::{Duration, Utc};

fn ev(id: &str, ts: i64, text: &str) -> NewLineEvent {
    NewLineEvent {
        webhook_event_id: id.to_owned(),
        event_ts_ms: ts,
        payload: serde_json::json!({ "webhookEventId": id, "timestamp": ts, "text": text })
            .to_string(),
    }
}

/// Duplicate ids (within one call and across calls) are new only once.
#[tokio::test]
async fn insert_new_dedupes_within_and_across_calls() {
    let store = Store::open_in_memory().await.unwrap();
    let e = store.line_events();
    let now = Utc::now();
    let fresh = e
        .insert_new(&[ev("a", 1, "x"), ev("b", 2, "y"), ev("a", 1, "x")], now)
        .await
        .unwrap();
    assert_eq!(fresh, vec!["a".to_owned(), "b".to_owned()]);
    let again = e
        .insert_new(&[ev("b", 2, "y"), ev("c", 3, "z")], now)
        .await
        .unwrap();
    assert_eq!(again, vec!["c".to_owned()]);
}

/// Dedupe survives a restart (a second store on the same file), also after
/// the event was handled.
#[tokio::test]
async fn dedupe_survives_reopening_the_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("agents.db");
    {
        let store = Store::open(&path).await.unwrap();
        let e = store.line_events();
        assert_eq!(
            e.insert_new(&[ev("a", 1, "x")], Utc::now())
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(e.claim("a", Utc::now()).await.unwrap().is_some());
    }
    let store = Store::open(&path).await.unwrap();
    let fresh = store
        .line_events()
        .insert_new(&[ev("a", 1, "x")], Utc::now())
        .await
        .unwrap();
    assert!(
        fresh.is_empty(),
        "redelivery after restart was new: {fresh:?}"
    );
}

/// Claiming hands out the payload exactly once.
#[tokio::test]
async fn claim_returns_the_payload_once() {
    let store = Store::open_in_memory().await.unwrap();
    let e = store.line_events();
    let raw = ev("a", 1, "hello");
    e.insert_new(std::slice::from_ref(&raw), Utc::now())
        .await
        .unwrap();
    assert_eq!(e.claim("a", Utc::now()).await.unwrap(), Some(raw.payload));
    assert_eq!(e.claim("a", Utc::now()).await.unwrap(), None);
    assert_eq!(e.claim("unknown", Utc::now()).await.unwrap(), None);
    assert!(e.list_pending(None).await.unwrap().is_empty());
}

/// Concurrent claims of one event: one winner.
#[tokio::test]
async fn concurrent_claims_have_one_winner() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("agents.db")).await.unwrap();
    let e = store.line_events();
    e.insert_new(&[ev("a", 1, "x")], Utc::now()).await.unwrap();
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let e = store.line_events();
            tokio::spawn(async move { e.claim("a", Utc::now()).await.unwrap() })
        })
        .collect();
    let mut wins = 0;
    for h in handles {
        if h.await.unwrap().is_some() {
            wins += 1;
        }
    }
    assert_eq!(wins, 1);
}

/// Pending events come in event-time order, then receipt order.
#[tokio::test]
async fn pending_is_in_event_time_order() {
    let store = Store::open_in_memory().await.unwrap();
    let e = store.line_events();
    let now = Utc::now();
    e.insert_new(&[ev("late", 300, "")], now - Duration::seconds(50))
        .await
        .unwrap();
    e.insert_new(&[ev("early", 100, "")], now - Duration::seconds(10))
        .await
        .unwrap();
    e.insert_new(&[ev("tie-b", 200, "")], now - Duration::seconds(5))
        .await
        .unwrap();
    e.insert_new(&[ev("tie-a", 200, "")], now - Duration::seconds(40))
        .await
        .unwrap();
    let ids: Vec<String> = e
        .list_pending(None)
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.webhook_event_id)
        .collect();
    assert_eq!(ids, vec!["early", "tie-a", "tie-b", "late"]);

    let older: Vec<String> = e
        .list_pending(Some(now - Duration::seconds(30)))
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.webhook_event_id)
        .collect();
    assert_eq!(older, vec!["tie-a", "late"]);
}

/// Skipping stale events drops their content and reports only counts and
/// times; skipped events can no longer be claimed.
#[tokio::test]
async fn skip_older_than_reports_counts_and_times() {
    let store = Store::open_in_memory().await.unwrap();
    let e = store.line_events();
    let now = Utc::now();
    let t1 = now - Duration::hours(3);
    let t2 = now - Duration::hours(2);
    e.insert_new(&[ev("a", 1, "secret-a")], t1).await.unwrap();
    e.insert_new(&[ev("b", 2, "secret-b")], t2).await.unwrap();
    e.insert_new(&[ev("c", 3, "fresh")], now).await.unwrap();

    let s = e
        .skip_older_than(now - Duration::minutes(30), now)
        .await
        .unwrap()
        .expect("skipped some");
    assert_eq!(s.count, 2);
    assert!((s.oldest_received_at - t1).num_seconds().abs() <= 1);
    assert!((s.newest_received_at - t2).num_seconds().abs() <= 1);
    let dbg = format!("{s:?}");
    assert!(!dbg.contains("secret"), "{dbg}");

    assert_eq!(e.claim("a", now).await.unwrap(), None);
    let left: Vec<String> = e
        .list_pending(None)
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.webhook_event_id)
        .collect();
    assert_eq!(left, vec!["c"]);
    assert!(
        e.skip_older_than(now - Duration::minutes(30), now)
            .await
            .unwrap()
            .is_none()
    );
    // Skipped ids still count for dedupe.
    assert!(
        e.insert_new(&[ev("a", 1, "x")], now)
            .await
            .unwrap()
            .is_empty()
    );
}

/// Retention: finished (done or skipped) records past it are deleted,
/// younger ones and fresh pending ones kept.
#[tokio::test]
async fn prune_deletes_records_past_retention() {
    let store = Store::open_in_memory().await.unwrap();
    let e = store.line_events();
    let now = Utc::now();
    let old = now - Duration::days(10);
    e.insert_new(
        &[
            ev("done-old", 1, ""),
            ev("done-new", 2, ""),
            ev("skipped-old", 3, ""),
        ],
        old,
    )
    .await
    .unwrap();
    e.insert_new(&[ev("pending-new", 5, "")], now)
        .await
        .unwrap();
    e.claim("done-old", now - Duration::days(8))
        .await
        .unwrap()
        .unwrap();
    e.claim("done-new", now - Duration::days(6))
        .await
        .unwrap()
        .unwrap();
    e.skip_older_than(old + Duration::seconds(1), now - Duration::days(8))
        .await
        .unwrap();

    let p = e.prune(Duration::days(7)).await.unwrap();
    assert_eq!(p.finished, 2, "{p:?}");

    // Only the younger records are left: a deleted id is unknown again.
    let fresh = e
        .insert_new(
            &[
                ev("done-old", 1, ""),
                ev("done-new", 2, ""),
                ev("skipped-old", 3, ""),
                ev("pending-new", 5, ""),
            ],
            now,
        )
        .await
        .unwrap();
    assert_eq!(fresh, vec!["done-old", "skipped-old"]);
}

/// A record still pending past the retention is removed by the clean-up.
#[tokio::test]
async fn prune_removes_pending_past_retention() {
    let store = Store::open_in_memory().await.unwrap();
    let e = store.line_events();
    let now = Utc::now();
    e.insert_new(&[ev("stuck", 1, "content")], now - Duration::days(9))
        .await
        .unwrap();
    e.insert_new(&[ev("recent", 2, "content")], now - Duration::days(1))
        .await
        .unwrap();
    let p = e.prune(Duration::days(7)).await.unwrap();
    assert_eq!(p.expired_pending, 1, "{p:?}");
    let left: Vec<String> = e
        .list_pending(None)
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.webhook_event_id)
        .collect();
    assert_eq!(left, vec!["recent"]);
    assert_eq!(e.claim("stuck", now).await.unwrap(), None);
}
