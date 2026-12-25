//! Durable LINE webhook events (line-durable-webhook-events D1-D4).
//!
//! Every event is saved before the webhook answers, so events survive a
//! restart and redelivery is deduplicated durably. Rows are not tenant
//! scoped: the tenant is only known at dispatch time. `payload` (the single
//! event's raw JSON) is dropped as soon as the event is claimed or skipped.

use chrono::{DateTime, Duration, Utc};
use sqlx::SqlitePool;

use crate::{Result, now, ts};

/// One event to save (see [`LineEventStore::insert_new`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewLineEvent {
    pub webhook_event_id: String,
    /// The event's own `timestamp` (milliseconds since the epoch).
    pub event_ts_ms: i64,
    /// The single event's raw JSON.
    pub payload: String,
}

/// A stored event still waiting to be handled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingLineEvent {
    pub webhook_event_id: String,
    pub event_ts_ms: i64,
    pub received_at: DateTime<Utc>,
}

/// Outcome of [`LineEventStore::skip_older_than`]: only counts and times,
/// never content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedLineEvents {
    pub count: u64,
    pub oldest_received_at: DateTime<Utc>,
    pub newest_received_at: DateTime<Utc>,
}

/// Outcome of [`LineEventStore::prune`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PrunedLineEvents {
    /// Finished (`done` / `skipped`) rows deleted.
    pub finished: u64,
    /// Rows still `pending` past retention: skipped, then deleted.
    pub expired_pending: u64,
}

/// Access to `line_webhook_events` (`store.line_events()`).
#[derive(Clone)]
pub struct LineEventStore {
    pool: SqlitePool,
}

impl crate::Store {
    /// Durable LINE webhook events (not tenant scoped).
    pub fn line_events(&self) -> LineEventStore {
        LineEventStore {
            pool: self.pool.clone(),
        }
    }
}

impl LineEventStore {
    /// Saves `events` in one transaction and returns the ids that were new,
    /// in input order. Ids already stored (in any state) are not touched,
    /// which is the durable deduplication. Duplicates within `events` count
    /// once.
    pub async fn insert_new(
        &self,
        events: &[NewLineEvent],
        received_at: DateTime<Utc>,
    ) -> Result<Vec<String>> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let mut fresh = Vec::new();
        for e in events {
            let done = sqlx::query(
                "INSERT INTO line_webhook_events \
                 (webhook_event_id, event_ts_ms, received_at, payload, state) \
                 VALUES (?, ?, ?, ?, 'pending') \
                 ON CONFLICT (webhook_event_id) DO NOTHING",
            )
            .bind(&e.webhook_event_id)
            .bind(e.event_ts_ms)
            .bind(ts(received_at))
            .bind(&e.payload)
            .execute(&mut *tx)
            .await?;
            if done.rows_affected() == 1 {
                fresh.push(e.webhook_event_id.clone());
            }
        }
        tx.commit().await?;
        Ok(fresh)
    }

    /// Atomically takes the event: `pending` becomes `done`, the payload is
    /// cleared and returned. `None` when the id is unknown or was already
    /// claimed, skipped or finished, so only one caller ever gets the payload.
    pub async fn claim(&self, webhook_event_id: &str, at: DateTime<Utc>) -> Result<Option<String>> {
        // A pending row's payload never changes, so reading it first is
        // safe: only the caller whose guarded UPDATE changes the row wins.
        let payload: Option<Option<String>> = sqlx::query_scalar(
            "SELECT payload FROM line_webhook_events \
             WHERE webhook_event_id = ? AND state = 'pending'",
        )
        .bind(webhook_event_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(Some(payload)) = payload else {
            return Ok(None);
        };
        let won = sqlx::query(
            "UPDATE line_webhook_events \
             SET state = 'done', payload = NULL, finished_at = ? \
             WHERE webhook_event_id = ? AND state = 'pending'",
        )
        .bind(ts(at))
        .bind(webhook_event_id)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok((won == 1).then_some(payload))
    }

    /// `pending` events by `event_ts_ms`, then `received_at`; with
    /// `received_before` only those received strictly before it.
    pub async fn list_pending(
        &self,
        received_before: Option<DateTime<Utc>>,
    ) -> Result<Vec<PendingLineEvent>> {
        let rows: Vec<(String, i64, DateTime<Utc>)> = sqlx::query_as(
            "SELECT webhook_event_id, event_ts_ms, received_at FROM line_webhook_events \
             WHERE state = 'pending' AND (?1 IS NULL OR received_at < ?1) \
             ORDER BY event_ts_ms, received_at, webhook_event_id",
        )
        .bind(received_before.map(ts))
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(
                |(webhook_event_id, event_ts_ms, received_at)| PendingLineEvent {
                    webhook_event_id,
                    event_ts_ms,
                    received_at,
                },
            )
            .collect())
    }

    /// Marks `pending` events received strictly before `received_before` as
    /// `skipped` (payload cleared). `None` when nothing matched.
    pub async fn skip_older_than(
        &self,
        received_before: DateTime<Utc>,
        at: DateTime<Utc>,
    ) -> Result<Option<SkippedLineEvents>> {
        let rows: Vec<DateTime<Utc>> = sqlx::query_scalar(
            "UPDATE line_webhook_events \
             SET state = 'skipped', payload = NULL, finished_at = ? \
             WHERE state = 'pending' AND received_at < ? \
             RETURNING received_at",
        )
        .bind(ts(at))
        .bind(ts(received_before))
        .fetch_all(&self.pool)
        .await?;
        let (Some(min), Some(max)) = (rows.iter().min(), rows.iter().max()) else {
            return Ok(None);
        };
        Ok(Some(SkippedLineEvents {
            count: rows.len() as u64,
            oldest_received_at: *min,
            newest_received_at: *max,
        }))
    }

    /// Deletes finished rows whose `finished_at` is older than `retention`,
    /// and rows still `pending` that were received before that (skipped,
    /// then deleted: they are never handled late).
    pub async fn prune(&self, retention: Duration) -> Result<PrunedLineEvents> {
        let cutoff = ts(now() - retention);
        let mut tx = crate::begin_write(&self.pool).await?;
        let expired_pending = sqlx::query(
            "DELETE FROM line_webhook_events WHERE state = 'pending' AND received_at < ?",
        )
        .bind(cutoff)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let finished = sqlx::query(
            "DELETE FROM line_webhook_events WHERE state != 'pending' AND finished_at < ?",
        )
        .bind(cutoff)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(PrunedLineEvents {
            finished,
            expired_pending,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;

    fn ev(id: &str, ts_ms: i64) -> NewLineEvent {
        NewLineEvent {
            webhook_event_id: id.to_owned(),
            event_ts_ms: ts_ms,
            payload: format!("{{\"id\":\"{id}\"}}"),
        }
    }

    async fn raw(store: &Store, id: &str) -> Option<(String, Option<String>, Option<String>)> {
        sqlx::query_as(
            "SELECT state, payload, finished_at FROM line_webhook_events WHERE webhook_event_id = ?",
        )
        .bind(id)
        .fetch_optional(store.pool())
        .await
        .unwrap()
    }

    async fn set_received(store: &Store, id: &str, at: DateTime<Utc>) {
        sqlx::query("UPDATE line_webhook_events SET received_at = ? WHERE webhook_event_id = ?")
            .bind(ts(at))
            .bind(id)
            .execute(store.pool())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn insert_new_reports_only_new_ids_and_never_overwrites() {
        let store = Store::open_in_memory().await.unwrap();
        let q = store.line_events();
        let t = now();
        let fresh = q
            .insert_new(&[ev("a", 1), ev("b", 2), ev("a", 1)], t)
            .await
            .unwrap();
        assert_eq!(fresh, ["a", "b"]);
        let fresh = q.insert_new(&[ev("b", 2), ev("c", 3)], t).await.unwrap();
        assert_eq!(fresh, ["c"]);
        // Already finished ids are not re-inserted either.
        q.claim("a", t).await.unwrap().unwrap();
        assert!(q.insert_new(&[ev("a", 1)], t).await.unwrap().is_empty());
        assert_eq!(raw(&store, "a").await.unwrap().0, "done");
    }

    #[tokio::test]
    async fn claim_returns_payload_once_and_clears_it() {
        let store = Store::open_in_memory().await.unwrap();
        let q = store.line_events();
        q.insert_new(&[ev("a", 1)], now()).await.unwrap();
        assert_eq!(
            q.claim("a", now()).await.unwrap().unwrap(),
            "{\"id\":\"a\"}"
        );
        assert!(q.claim("a", now()).await.unwrap().is_none());
        assert!(q.claim("nope", now()).await.unwrap().is_none());
        let (state, payload, finished) = raw(&store, "a").await.unwrap();
        assert_eq!((state.as_str(), payload), ("done", None));
        assert!(finished.is_some());
    }

    #[tokio::test]
    async fn concurrent_claims_give_the_payload_to_exactly_one() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).await.unwrap();
        let q = store.line_events();
        q.insert_new(&[ev("a", 1)], now()).await.unwrap();
        let mut set = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let q = q.clone();
            set.spawn(async move { q.claim("a", now()).await.unwrap() });
        }
        let mut winners = 0;
        while let Some(r) = set.join_next().await {
            winners += usize::from(r.unwrap().is_some());
        }
        assert_eq!(winners, 1);
    }

    #[tokio::test]
    async fn list_pending_orders_by_event_time_then_receipt_and_filters() {
        let store = Store::open_in_memory().await.unwrap();
        let q = store.line_events();
        let t = now();
        q.insert_new(&[ev("late", 30), ev("early", 10), ev("tie2", 20)], t)
            .await
            .unwrap();
        q.insert_new(&[ev("tie1", 20)], t - Duration::seconds(5))
            .await
            .unwrap();
        q.insert_new(&[ev("done", 5)], t).await.unwrap();
        q.claim("done", t).await.unwrap();
        let ids = |v: Vec<PendingLineEvent>| {
            v.into_iter()
                .map(|e| e.webhook_event_id)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(q.list_pending(None).await.unwrap()),
            ["early", "tie1", "tie2", "late"]
        );
        assert_eq!(
            ids(q
                .list_pending(Some(t - Duration::seconds(1)))
                .await
                .unwrap()),
            ["tie1"]
        );
    }

    #[tokio::test]
    async fn skip_older_than_marks_old_pending_only() {
        let store = Store::open_in_memory().await.unwrap();
        let q = store.line_events();
        let t = now();
        q.insert_new(
            &[ev("old1", 1), ev("old2", 2), ev("new", 3), ev("fin", 4)],
            t,
        )
        .await
        .unwrap();
        set_received(&store, "old1", t - Duration::minutes(50)).await;
        set_received(&store, "old2", t - Duration::minutes(40)).await;
        set_received(&store, "fin", t - Duration::minutes(45)).await;
        q.claim("fin", t).await.unwrap();

        assert!(
            q.skip_older_than(t - Duration::hours(2), t)
                .await
                .unwrap()
                .is_none()
        );
        let s = q
            .skip_older_than(t - Duration::minutes(30), t)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(s.count, 2);
        assert_eq!(s.oldest_received_at, ts(t - Duration::minutes(50)));
        assert_eq!(s.newest_received_at, ts(t - Duration::minutes(40)));
        let (state, payload, finished) = raw(&store, "old1").await.unwrap();
        assert_eq!((state.as_str(), payload), ("skipped", None));
        assert!(finished.is_some());
        assert_eq!(raw(&store, "fin").await.unwrap().0, "done");
        assert_eq!(raw(&store, "new").await.unwrap().0, "pending");
        // A skipped event can no longer be claimed.
        assert!(q.claim("old1", t).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn prune_deletes_old_finished_and_expired_pending() {
        let store = Store::open_in_memory().await.unwrap();
        let q = store.line_events();
        let t = now();
        let ids = ["done_old", "done_new", "skip_old", "pend_old", "pend_new"];
        let evs: Vec<_> = ids.iter().zip(1..).map(|(i, n)| ev(i, n)).collect();
        q.insert_new(&evs, t).await.unwrap();
        set_received(&store, "pend_old", t - Duration::days(8)).await;
        set_received(&store, "skip_old", t - Duration::days(10)).await;
        q.claim("done_old", t - Duration::days(10)).await.unwrap();
        q.claim("done_new", t - Duration::days(1)).await.unwrap();
        q.skip_older_than(t - Duration::days(9), t - Duration::days(9))
            .await
            .unwrap();

        let p = q.prune(Duration::days(7)).await.unwrap();
        assert_eq!(
            p,
            PrunedLineEvents {
                finished: 2,
                expired_pending: 1
            }
        );
        assert!(raw(&store, "done_old").await.is_none());
        assert!(raw(&store, "skip_old").await.is_none());
        assert!(raw(&store, "pend_old").await.is_none());
        assert!(raw(&store, "done_new").await.is_some());
        assert_eq!(raw(&store, "pend_new").await.unwrap().0, "pending");
    }
}
