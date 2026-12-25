//! The inbound event queue (inbound-ingress-split D2, D3).
//!
//! The ingress saves every Discord message, Discord interaction and LINE
//! event with [`InboundEventStore::insert_new`] before acknowledging it; the
//! id is the durable deduplication. The worker takes events with
//! [`InboundEventStore::claim_next`]: the oldest `pending` event whose chat
//! (`chat_key`) has no `claimed` event, so the events of one chat are handled
//! one at a time and in the order they were received, while different chats
//! proceed concurrently. A claimed event is never handled again (at most
//! once): it ends `done` via [`InboundEventStore::finish`], or `skipped` when
//! its lease runs out ([`InboundEventStore::expire_leases`]). The payload is
//! cleared whenever an event ends.
//!
//! Rows are not tenant scoped: the tenant is only known at dispatch time.
//! Every write runs in a `BEGIN IMMEDIATE` transaction, because the ingress
//! and the worker may be separate processes writing the same file.

use chrono::{DateTime, Duration, Utc};
use sqlx::SqlitePool;

use crate::{Result, StoreError, now, ts};

/// Where an event came from (`source` column).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InboundSource {
    Discord,
    Line,
}

impl InboundSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Discord => "discord",
            Self::Line => "line",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "discord" => Some(Self::Discord),
            "line" => Some(Self::Line),
            _ => None,
        }
    }
}

/// One event to save.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewInboundEvent {
    /// Globally unique, prefixed by source: `discord:msg:<id>`,
    /// `discord:ix:<id>`, `line:<webhookEventId>`.
    pub id: String,
    pub source: InboundSource,
    /// `message` / `command` / `component` for Discord; the LINE event type.
    pub kind: String,
    /// The connection that received it: `own:<tenant id>`, `shared` or `line`.
    pub connection: String,
    /// The unit of ordering (design D4).
    pub chat_key: String,
    /// The source's own event time (milliseconds since the epoch).
    pub event_ts_ms: i64,
    /// Format version of `payload`.
    pub payload_v: u32,
    /// The normalized event JSON. Never log it.
    pub payload: String,
}

/// An event handed to one worker by [`InboundEventStore::claim_next`].
#[derive(Clone, PartialEq, Eq)]
pub struct ClaimedInboundEvent {
    pub id: String,
    pub source: InboundSource,
    pub kind: String,
    pub connection: String,
    pub chat_key: String,
    pub event_ts_ms: i64,
    pub received_at: DateTime<Utc>,
    pub payload_v: u32,
    /// Never log it.
    pub payload: String,
}

impl std::fmt::Debug for ClaimedInboundEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClaimedInboundEvent")
            .field("id", &self.id)
            .field("source", &self.source)
            .field("kind", &self.kind)
            .field("connection", &self.connection)
            .field("chat_key", &self.chat_key)
            .field("event_ts_ms", &self.event_ts_ms)
            .field("received_at", &self.received_at)
            .field("payload_v", &self.payload_v)
            .field("payload", &"<redacted>")
            .finish()
    }
}

/// How a claimed event ended ([`InboundEventStore::finish`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InboundOutcome {
    /// Handled, or deliberately not handled (not addressed to the bot, ...).
    Done,
    /// Could not be handled (unknown payload version, unparsable payload).
    Skipped,
}

/// Outcome of [`InboundEventStore::skip_older_than`]: only counts and times,
/// never content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedInboundEvents {
    pub count: u64,
    pub oldest_received_at: DateTime<Utc>,
    pub newest_received_at: DateTime<Utc>,
}

/// Outcome of [`InboundEventStore::prune`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PrunedInboundEvents {
    /// Finished (`done` / `skipped`) rows deleted.
    pub finished: u64,
    /// Rows still `pending` or `claimed` past retention: deleted without
    /// being handled.
    pub expired_unfinished: u64,
}

/// Access to `inbound_events` (`store.inbound_events()`).
#[derive(Clone)]
pub struct InboundEventStore {
    pool: SqlitePool,
}

impl crate::Store {
    /// The inbound event queue (not tenant scoped).
    pub fn inbound_events(&self) -> InboundEventStore {
        InboundEventStore {
            pool: self.pool.clone(),
        }
    }
}

type ClaimedRow = (
    String,
    String,
    String,
    String,
    String,
    i64,
    DateTime<Utc>,
    i64,
    Option<String>,
);

impl InboundEventStore {
    /// Saves `event` as `pending` with `received_at`. Returns `true` when it
    /// is new, `false` when an event with the same id already exists in any
    /// state (which is left untouched): the durable deduplication.
    pub async fn insert_new(
        &self,
        event: &NewInboundEvent,
        received_at: DateTime<Utc>,
    ) -> Result<bool> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let inserted = sqlx::query(
            "INSERT INTO inbound_events \
             (id, source, kind, connection, chat_key, event_ts_ms, received_at, \
              payload_v, payload, state) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending') \
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(&event.id)
        .bind(event.source.as_str())
        .bind(&event.kind)
        .bind(&event.connection)
        .bind(&event.chat_key)
        .bind(event.event_ts_ms)
        .bind(ts(received_at))
        .bind(i64::from(event.payload_v))
        .bind(&event.payload)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(inserted == 1)
    }

    /// Claims the oldest `pending` event (by `received_at`, then
    /// `event_ts_ms`, then insertion order: the events of one LINE webhook
    /// share both times and keep the order they arrived in) whose `chat_key` has no `claimed` event:
    /// sets it `claimed` by `worker` with `lease_until = at + lease` and
    /// returns it. `None` when nothing is claimable. Two concurrent callers,
    /// in the same or different processes, never get the same event nor two
    /// events of the same chat.
    pub async fn claim_next(
        &self,
        worker: &str,
        lease: Duration,
        at: DateTime<Utc>,
    ) -> Result<Option<ClaimedInboundEvent>> {
        // BEGIN IMMEDIATE takes the write lock up front, so the selection and
        // the guarded update see the same state across processes.
        let mut tx = crate::begin_write(&self.pool).await?;
        let id: Option<String> = sqlx::query_scalar(
            "SELECT e.id FROM inbound_events e \
             WHERE e.state = 'pending' \
               AND NOT EXISTS (SELECT 1 FROM inbound_events c \
                               WHERE c.state = 'claimed' AND c.chat_key = e.chat_key) \
             ORDER BY e.received_at, e.event_ts_ms, e.rowid \
             LIMIT 1",
        )
        .fetch_optional(&mut *tx)
        .await?;
        let Some(id) = id else {
            tx.commit().await?;
            return Ok(None);
        };
        let row: Option<ClaimedRow> = sqlx::query_as(
            "UPDATE inbound_events \
             SET state = 'claimed', claimed_by = ?, lease_until = ? \
             WHERE id = ? AND state = 'pending' \
             RETURNING id, source, kind, connection, chat_key, event_ts_ms, received_at, \
                       payload_v, payload",
        )
        .bind(worker)
        .bind(ts(at + lease))
        .bind(&id)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        let Some((id, source, kind, connection, chat_key, event_ts_ms, received_at, v, payload)) =
            row
        else {
            return Ok(None);
        };
        let source = InboundSource::parse(&source)
            .ok_or_else(|| StoreError::Corrupt(format!("unknown inbound source {source:?}")))?;
        let payload_v = u32::try_from(v)
            .map_err(|_| StoreError::Corrupt(format!("invalid inbound payload_v {v}")))?;
        let payload = payload.ok_or_else(|| {
            StoreError::Corrupt(format!("pending inbound event {id} has no payload"))
        })?;
        Ok(Some(ClaimedInboundEvent {
            id,
            source,
            kind,
            connection,
            chat_key,
            event_ts_ms,
            received_at,
            payload_v,
            payload,
        }))
    }

    /// Extends the lease of events still `claimed` by `worker` to `until`.
    /// Returns how many were extended (events no longer claimed by `worker`
    /// are ignored).
    pub async fn renew_leases(
        &self,
        ids: &[String],
        worker: &str,
        until: DateTime<Utc>,
    ) -> Result<u64> {
        if ids.is_empty() {
            return Ok(0);
        }
        let mut tx = crate::begin_write(&self.pool).await?;
        let mut renewed = 0;
        for id in ids {
            renewed += sqlx::query(
                "UPDATE inbound_events SET lease_until = ? \
                 WHERE id = ? AND state = 'claimed' AND claimed_by = ?",
            )
            .bind(ts(until))
            .bind(id)
            .bind(worker)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }
        tx.commit().await?;
        Ok(renewed)
    }

    /// Ends an event `claimed` by `worker`: state `done` or `skipped`,
    /// payload NULL, `finished_at = at`. Returns `false` (and changes
    /// nothing) when the event is not claimed by `worker` any more, e.g.
    /// because its lease expired.
    pub async fn finish(
        &self,
        id: &str,
        worker: &str,
        outcome: InboundOutcome,
        at: DateTime<Utc>,
    ) -> Result<bool> {
        let state = match outcome {
            InboundOutcome::Done => "done",
            InboundOutcome::Skipped => "skipped",
        };
        let mut tx = crate::begin_write(&self.pool).await?;
        let changed = sqlx::query(
            "UPDATE inbound_events SET state = ?, payload = NULL, finished_at = ? \
             WHERE id = ? AND state = 'claimed' AND claimed_by = ?",
        )
        .bind(state)
        .bind(ts(at))
        .bind(id)
        .bind(worker)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(changed == 1)
    }

    /// Marks `claimed` events whose lease ended before `at` as `skipped`
    /// (payload cleared, `finished_at = at`): they are never handled again.
    /// Returns their ids (for a log line without content).
    pub async fn expire_leases(&self, at: DateTime<Utc>) -> Result<Vec<String>> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let mut ids: Vec<String> = sqlx::query_scalar(
            "UPDATE inbound_events SET state = 'skipped', payload = NULL, finished_at = ?1 \
             WHERE state = 'claimed' AND lease_until < ?1 \
             RETURNING id",
        )
        .bind(ts(at))
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        ids.sort();
        Ok(ids)
    }

    /// Marks `pending` events received strictly before `received_before` as
    /// `skipped` (payload cleared, `finished_at = at`). With `id_prefix`,
    /// only events whose id starts with it (e.g. `discord:ix:` for
    /// interactions). `None` when nothing matched.
    pub async fn skip_older_than(
        &self,
        received_before: DateTime<Utc>,
        id_prefix: Option<&str>,
        at: DateTime<Utc>,
    ) -> Result<Option<SkippedInboundEvents>> {
        let mut tx = crate::begin_write(&self.pool).await?;
        // substr instead of LIKE: ids may contain `_` / `%`.
        let rows: Vec<DateTime<Utc>> = sqlx::query_scalar(
            "UPDATE inbound_events SET state = 'skipped', payload = NULL, finished_at = ?1 \
             WHERE state = 'pending' AND received_at < ?2 \
               AND (?3 IS NULL OR substr(id, 1, length(?3)) = ?3) \
             RETURNING received_at",
        )
        .bind(ts(at))
        .bind(ts(received_before))
        .bind(id_prefix)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let (Some(min), Some(max)) = (rows.iter().min(), rows.iter().max()) else {
            return Ok(None);
        };
        Ok(Some(SkippedInboundEvents {
            count: rows.len() as u64,
            oldest_received_at: *min,
            newest_received_at: *max,
        }))
    }

    /// Deletes finished rows whose `finished_at` is older than `retention`,
    /// and unfinished rows received before that.
    pub async fn prune(&self, retention: Duration) -> Result<PrunedInboundEvents> {
        let cutoff = ts(now() - retention);
        let mut tx = crate::begin_write(&self.pool).await?;
        let expired_unfinished = sqlx::query(
            "DELETE FROM inbound_events \
             WHERE state IN ('pending', 'claimed') AND received_at < ?",
        )
        .bind(cutoff)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let finished = sqlx::query(
            "DELETE FROM inbound_events \
             WHERE state IN ('done', 'skipped') AND finished_at < ?",
        )
        .bind(cutoff)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(PrunedInboundEvents {
            finished,
            expired_unfinished,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::REQUIRED_MIGRATION;
    use crate::Store;
    use crate::test_util::migrator_up_to;

    fn ev(id: &str, chat: &str, ts_ms: i64) -> NewInboundEvent {
        NewInboundEvent {
            id: id.to_owned(),
            source: InboundSource::Discord,
            kind: "message".to_owned(),
            connection: "shared".to_owned(),
            chat_key: chat.to_owned(),
            event_ts_ms: ts_ms,
            payload_v: 1,
            payload: format!("{{\"id\":\"{id}\"}}"),
        }
    }

    type RawRow = (
        String,
        Option<String>,
        Option<String>,
        Option<DateTime<Utc>>,
        Option<DateTime<Utc>>,
    );

    /// state, payload, claimed_by, lease_until, finished_at
    async fn raw(store: &Store, id: &str) -> Option<RawRow> {
        sqlx::query_as(
            "SELECT state, payload, claimed_by, lease_until, finished_at \
             FROM inbound_events WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(store.pool())
        .await
        .unwrap()
    }

    fn lease() -> Duration {
        Duration::minutes(15)
    }

    #[tokio::test]
    async fn insert_new_deduplicates_and_never_overwrites() {
        let store = Store::open_in_memory().await.unwrap();
        let q = store.inbound_events();
        let t = now();
        assert!(q.insert_new(&ev("a", "c1", 1), t).await.unwrap());
        let mut again = ev("a", "c2", 99);
        again.payload = "{\"other\":true}".to_owned();
        assert!(!q.insert_new(&again, t).await.unwrap());

        let claimed = q.claim_next("w", lease(), t).await.unwrap().unwrap();
        assert_eq!(claimed.chat_key, "c1");
        assert_eq!(claimed.event_ts_ms, 1);
        assert_eq!(claimed.payload, "{\"id\":\"a\"}");
        // A redelivery of a claimed or finished event is still a duplicate.
        assert!(!q.insert_new(&ev("a", "c1", 1), t).await.unwrap());
        assert!(q.finish("a", "w", InboundOutcome::Done, t).await.unwrap());
        assert!(!q.insert_new(&ev("a", "c1", 1), t).await.unwrap());
        assert_eq!(raw(&store, "a").await.unwrap().0, "done");
    }

    #[tokio::test]
    async fn claim_returns_all_fields_and_sets_lease() {
        let store = Store::open_in_memory().await.unwrap();
        let q = store.inbound_events();
        let t = now();
        let e = NewInboundEvent {
            id: "line:x".to_owned(),
            source: InboundSource::Line,
            kind: "message".to_owned(),
            connection: "line".to_owned(),
            chat_key: "line:group:G".to_owned(),
            event_ts_ms: 1234,
            payload_v: 3,
            payload: "{\"secret\":1}".to_owned(),
        };
        q.insert_new(&e, t).await.unwrap();
        let c = q.claim_next("worker-1", lease(), t).await.unwrap().unwrap();
        assert_eq!(
            c,
            ClaimedInboundEvent {
                id: e.id.clone(),
                source: InboundSource::Line,
                kind: e.kind.clone(),
                connection: e.connection.clone(),
                chat_key: e.chat_key.clone(),
                event_ts_ms: 1234,
                received_at: t,
                payload_v: 3,
                payload: e.payload.clone(),
            }
        );
        let (state, payload, by, until, finished) = raw(&store, "line:x").await.unwrap();
        assert_eq!(state, "claimed");
        assert_eq!(payload, Some(e.payload.clone()));
        assert_eq!(by.as_deref(), Some("worker-1"));
        assert_eq!(until, Some(t + lease()));
        assert_eq!(finished, None);
        assert!(!format!("{c:?}").contains("secret"), "payload is redacted");
        assert!(
            q.claim_next("worker-1", lease(), t)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn one_claimed_event_per_chat_but_chats_run_in_parallel() {
        let store = Store::open_in_memory().await.unwrap();
        let q = store.inbound_events();
        let t = now();
        q.insert_new(&ev("a1", "A", 1), t).await.unwrap();
        q.insert_new(&ev("a2", "A", 2), t).await.unwrap();
        q.insert_new(&ev("b1", "B", 3), t).await.unwrap();

        let first = q.claim_next("w1", lease(), t).await.unwrap().unwrap();
        assert_eq!(first.id, "a1");
        // Chat A is busy: the next claim goes to chat B.
        let second = q.claim_next("w2", lease(), t).await.unwrap().unwrap();
        assert_eq!(second.id, "b1");
        // a2 waits for a1.
        assert!(q.claim_next("w3", lease(), t).await.unwrap().is_none());

        assert!(q.finish("a1", "w1", InboundOutcome::Done, t).await.unwrap());
        let third = q.claim_next("w3", lease(), t).await.unwrap().unwrap();
        assert_eq!(third.id, "a2");
    }

    #[tokio::test]
    async fn claims_follow_received_at_then_event_time_then_insertion_order() {
        let store = Store::open_in_memory().await.unwrap();
        let q = store.inbound_events();
        let t = now();
        // Received later but with an older event time: received_at wins.
        q.insert_new(&ev("late", "c1", 1), t + Duration::seconds(10))
            .await
            .unwrap();
        q.insert_new(&ev("b", "c2", 50), t).await.unwrap();
        q.insert_new(&ev("a", "c3", 50), t).await.unwrap();
        q.insert_new(&ev("early", "c4", 100), t - Duration::seconds(10))
            .await
            .unwrap();
        q.insert_new(&ev("z", "c5", 20), t).await.unwrap();

        let mut order = Vec::new();
        while let Some(c) = q.claim_next("w", lease(), t).await.unwrap() {
            order.push(c.id);
        }
        // `b` and `a` tie on both times: saved first, claimed first (not by
        // id).
        assert_eq!(order, ["early", "z", "b", "a", "late"]);
    }

    #[tokio::test]
    async fn finish_clears_payload_and_requires_the_claimer() {
        let store = Store::open_in_memory().await.unwrap();
        let q = store.inbound_events();
        let t = now();
        q.insert_new(&ev("a", "c", 1), t).await.unwrap();
        q.insert_new(&ev("b", "d", 1), t).await.unwrap();
        // Not claimed yet.
        assert!(!q.finish("a", "w", InboundOutcome::Done, t).await.unwrap());
        q.claim_next("w", lease(), t).await.unwrap().unwrap();
        q.claim_next("w", lease(), t).await.unwrap().unwrap();
        assert!(
            !q.finish("a", "other", InboundOutcome::Done, t)
                .await
                .unwrap()
        );
        assert_eq!(raw(&store, "a").await.unwrap().0, "claimed");

        let done_at = t + Duration::seconds(3);
        assert!(
            q.finish("a", "w", InboundOutcome::Done, done_at)
                .await
                .unwrap()
        );
        let (state, payload, _, _, finished) = raw(&store, "a").await.unwrap();
        assert_eq!(state, "done");
        assert_eq!(payload, None);
        assert_eq!(finished, Some(done_at));
        // Finishing twice is a no-op.
        assert!(
            !q.finish("a", "w", InboundOutcome::Skipped, t)
                .await
                .unwrap()
        );
        assert_eq!(raw(&store, "a").await.unwrap().0, "done");

        assert!(
            q.finish("b", "w", InboundOutcome::Skipped, t)
                .await
                .unwrap()
        );
        let (state, payload, _, _, _) = raw(&store, "b").await.unwrap();
        assert_eq!(state, "skipped");
        assert_eq!(payload, None);
        assert!(q.claim_next("w", lease(), t).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn expired_leases_become_skipped_and_unblock_the_chat() {
        let store = Store::open_in_memory().await.unwrap();
        let q = store.inbound_events();
        let t = now();
        q.insert_new(&ev("a1", "A", 1), t).await.unwrap();
        q.insert_new(&ev("a2", "A", 2), t).await.unwrap();
        q.insert_new(&ev("b1", "B", 3), t).await.unwrap();
        q.claim_next("w", Duration::seconds(30), t).await.unwrap();
        q.claim_next("w", Duration::seconds(300), t).await.unwrap();

        // The lease of a1 still holds at its exact end.
        assert!(
            q.expire_leases(t + Duration::seconds(30))
                .await
                .unwrap()
                .is_empty()
        );
        let at = t + Duration::seconds(31);
        assert_eq!(q.expire_leases(at).await.unwrap(), ["a1"]);
        let (state, payload, _, _, finished) = raw(&store, "a1").await.unwrap();
        assert_eq!(state, "skipped");
        assert_eq!(payload, None);
        assert_eq!(finished, Some(at));
        assert_eq!(raw(&store, "b1").await.unwrap().0, "claimed");
        // The worker that lost the lease cannot finish it any more.
        assert!(!q.finish("a1", "w", InboundOutcome::Done, at).await.unwrap());
        assert_eq!(raw(&store, "a1").await.unwrap().0, "skipped");
        // Chat A continues with the next event; a1 is never handed out again.
        let next = q.claim_next("w", lease(), at).await.unwrap().unwrap();
        assert_eq!(next.id, "a2");
    }

    #[tokio::test]
    async fn renew_leases_extends_only_own_claims() {
        let store = Store::open_in_memory().await.unwrap();
        let q = store.inbound_events();
        let t = now();
        q.insert_new(&ev("a", "A", 1), t).await.unwrap();
        q.insert_new(&ev("b", "B", 1), t).await.unwrap();
        q.insert_new(&ev("c", "C", 1), t).await.unwrap();
        q.claim_next("w1", Duration::seconds(30), t).await.unwrap();
        q.claim_next("w2", Duration::seconds(30), t).await.unwrap();
        let until = t + Duration::seconds(600);
        let ids = ["a", "b", "c", "missing"].map(String::from);
        assert_eq!(q.renew_leases(&ids, "w1", until).await.unwrap(), 1);
        assert_eq!(raw(&store, "a").await.unwrap().3, Some(until));
        assert_eq!(
            raw(&store, "b").await.unwrap().3,
            Some(t + Duration::seconds(30))
        );
        assert_eq!(q.renew_leases(&[], "w1", until).await.unwrap(), 0);
        assert_eq!(
            q.expire_leases(t + Duration::seconds(60)).await.unwrap(),
            ["b"]
        );
    }

    #[tokio::test]
    async fn skip_older_than_reports_range_and_honors_prefix() {
        let store = Store::open_in_memory().await.unwrap();
        let q = store.inbound_events();
        let t = now();
        q.insert_new(&ev("discord:ix:1", "A", 1), t - Duration::seconds(900))
            .await
            .unwrap();
        q.insert_new(&ev("discord:msg:2", "B", 1), t - Duration::seconds(800))
            .await
            .unwrap();
        q.insert_new(&ev("discord:ix:3", "C", 1), t - Duration::seconds(700))
            .await
            .unwrap();
        q.insert_new(&ev("discord:ix:4", "D", 1), t).await.unwrap();
        // A claimed old event is not pending: untouched.
        q.insert_new(&ev("discord:ix:5", "E", 1), t - Duration::seconds(2000))
            .await
            .unwrap();
        let claimed = q.claim_next("w", lease(), t).await.unwrap().unwrap();
        assert_eq!(claimed.id, "discord:ix:5");

        assert_eq!(
            q.skip_older_than(t - Duration::seconds(5000), None, t)
                .await
                .unwrap(),
            None
        );
        let skipped = q
            .skip_older_than(t - Duration::seconds(600), Some("discord:ix:"), t)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            skipped,
            SkippedInboundEvents {
                count: 2,
                oldest_received_at: t - Duration::seconds(900),
                newest_received_at: t - Duration::seconds(700),
            }
        );
        for id in ["discord:ix:1", "discord:ix:3"] {
            let (state, payload, _, _, finished) = raw(&store, id).await.unwrap();
            assert_eq!(state, "skipped");
            assert_eq!(payload, None);
            assert_eq!(finished, Some(t));
        }
        assert_eq!(raw(&store, "discord:msg:2").await.unwrap().0, "pending");
        assert_eq!(raw(&store, "discord:ix:4").await.unwrap().0, "pending");
        assert_eq!(raw(&store, "discord:ix:5").await.unwrap().0, "claimed");

        // `_` in a prefix is literal, not a wildcard.
        assert_eq!(
            q.skip_older_than(t, Some("discord_msg"), t).await.unwrap(),
            None
        );
        let all = q
            .skip_older_than(t - Duration::seconds(1), None, t)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(all.count, 1);
        assert_eq!(raw(&store, "discord:msg:2").await.unwrap().0, "skipped");
    }

    #[tokio::test]
    async fn prune_deletes_old_finished_and_old_unfinished_rows() {
        let store = Store::open_in_memory().await.unwrap();
        let q = store.inbound_events();
        let t = now();
        let old = t - Duration::days(10);
        let retention = Duration::days(7);

        // Finished long ago; and received long ago but finished recently.
        q.insert_new(&ev("old-done", "A", 1), old).await.unwrap();
        q.insert_new(&ev("recent-done", "B", 1), old).await.unwrap();
        q.claim_next("w", lease(), old).await.unwrap();
        q.claim_next("w", lease(), old).await.unwrap();
        q.finish("old-done", "w", InboundOutcome::Done, old)
            .await
            .unwrap();
        q.finish("recent-done", "w", InboundOutcome::Skipped, t)
            .await
            .unwrap();
        // Old unfinished: claimed and pending.
        q.insert_new(&ev("old-claimed", "C", 1), old).await.unwrap();
        q.claim_next("w", lease(), old).await.unwrap();
        q.insert_new(&ev("old-pending", "D", 1), old).await.unwrap();
        // Recent pending.
        q.insert_new(&ev("new-pending", "E", 1), t).await.unwrap();

        let pruned = q.prune(retention).await.unwrap();
        assert_eq!(
            pruned,
            PrunedInboundEvents {
                finished: 1,
                expired_unfinished: 2,
            }
        );
        let mut left: Vec<String> = sqlx::query_scalar("SELECT id FROM inbound_events")
            .fetch_all(store.pool())
            .await
            .unwrap();
        left.sort();
        assert_eq!(left, ["new-pending", "recent-done"]);
        assert_eq!(
            q.prune(retention).await.unwrap(),
            PrunedInboundEvents::default()
        );
    }

    /// 1.1: pending rows of the old LINE table move to `inbound_events`;
    /// the old table is left as it was.
    #[tokio::test]
    async fn migration_copies_pending_line_events() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agents.db");
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(&path)
                    .create_if_missing(true),
            )
            .await
            .unwrap();
        migrator_up_to(REQUIRED_MIGRATION - 1)
            .run(&pool)
            .await
            .unwrap();

        let received = now() - Duration::seconds(30);
        let group = r#"{"type":"message","source":{"type":"group","groupId":"Cg","userId":"U1"}}"#;
        let user = r#"{"type":"follow","source":{"type":"user","userId":"U2"}}"#;
        let room = r#"{"type":"message","source":{"type":"room","roomId":"Rr","userId":"U3"}}"#;
        let unknown = r#"{"source":{}}"#;
        let rows: [(&str, i64, Option<&str>, &str); 7] = [
            ("g1", 1000, Some(group), "pending"),
            ("u1", 2000, Some(user), "pending"),
            ("r1", 3000, Some(room), "pending"),
            ("x1", 4000, Some(unknown), "pending"),
            ("bad", 5000, Some("not json {"), "pending"),
            ("done1", 6000, None, "done"),
            ("skip1", 7000, None, "skipped"),
        ];
        for (id, ts_ms, payload, state) in rows {
            sqlx::query(
                "INSERT INTO line_webhook_events \
                 (webhook_event_id, event_ts_ms, received_at, payload, state) \
                 VALUES (?, ?, ?, ?, ?)",
            )
            .bind(id)
            .bind(ts_ms)
            .bind(received)
            .bind(payload)
            .bind(state)
            .execute(&pool)
            .await
            .unwrap();
        }
        type OldRow = (String, i64, DateTime<Utc>, Option<String>, String);
        let old_query = "SELECT webhook_event_id, event_ts_ms, received_at, payload, state \
                         FROM line_webhook_events ORDER BY webhook_event_id";
        let before: Vec<OldRow> = sqlx::query_as(old_query).fetch_all(&pool).await.unwrap();
        pool.close().await;

        let store = Store::open(&path).await.unwrap();
        type NewRow = (
            String,
            String,
            String,
            String,
            String,
            i64,
            DateTime<Utc>,
            i64,
            Option<String>,
            String,
            Option<String>,
        );
        let migrated: Vec<NewRow> = sqlx::query_as(
            "SELECT id, source, kind, connection, chat_key, event_ts_ms, received_at, \
                    payload_v, payload, state, claimed_by \
             FROM inbound_events ORDER BY id",
        )
        .fetch_all(store.pool())
        .await
        .unwrap();
        let expect = |id: &str, kind: &str, chat: &str, ts_ms: i64, payload: &str| -> NewRow {
            (
                format!("line:{id}"),
                "line".to_owned(),
                kind.to_owned(),
                "line".to_owned(),
                chat.to_owned(),
                ts_ms,
                received,
                1,
                Some(payload.to_owned()),
                "pending".to_owned(),
                None,
            )
        };
        assert_eq!(
            migrated,
            [
                expect("g1", "message", "line:group:Cg", 1000, group),
                expect("r1", "message", "line:room:Rr", 3000, room),
                expect("u1", "follow", "line:user:U2", 2000, user),
                expect("x1", "unknown", "line:unknown", 4000, unknown),
            ]
        );
        let after: Vec<OldRow> = sqlx::query_as(old_query)
            .fetch_all(store.pool())
            .await
            .unwrap();
        assert_eq!(after, before, "the old table is unchanged");

        // The migrated events are claimable like new ones.
        let c = store
            .inbound_events()
            .claim_next("w", lease(), now())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(c.id, "line:g1");
        assert_eq!(c.source, InboundSource::Line);
        assert_eq!(c.payload_v, 1);
    }

    /// 1.4: an inserter and two claimers on separate pools (as the ingress
    /// and the worker processes would be) never surface SQLITE_BUSY, lose or
    /// double-claim an event, or hold two claims of one chat.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_insert_and_claim_on_separate_pools() {
        const EVENTS: usize = 2000;
        const CHATS: usize = 20;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agents.db");
        let ingress = Store::open(&path).await.unwrap();
        let worker = Store::open(&path).await.unwrap();

        let inserter = {
            let q = ingress.inbound_events();
            tokio::spawn(async move {
                for i in 0..EVENTS {
                    let chat = format!("chat{}", i % CHATS);
                    let e = ev(&format!("e{i:05}"), &chat, i as i64);
                    assert!(q.insert_new(&e, Utc::now()).await.expect("insert"));
                }
            })
        };

        let finished: Arc<Mutex<HashMap<String, u32>>> = Arc::default();
        let in_flight: Arc<Mutex<HashSet<String>>> = Arc::default();
        let mut claimers = Vec::new();
        for w in 0..2 {
            let q = worker.inbound_events();
            let finished = finished.clone();
            let in_flight = in_flight.clone();
            let name = format!("w{w}");
            claimers.push(tokio::spawn(async move {
                loop {
                    if finished.lock().unwrap().len() == EVENTS {
                        break;
                    }
                    let Some(c) = q
                        .claim_next(&name, Duration::minutes(10), Utc::now())
                        .await
                        .expect("claim")
                    else {
                        tokio::task::yield_now().await;
                        continue;
                    };
                    assert!(
                        in_flight.lock().unwrap().insert(c.chat_key.clone()),
                        "two claims in one chat"
                    );
                    tokio::task::yield_now().await;
                    // Leave the chat before finishing: another claim of the
                    // same chat can only follow the finish below.
                    in_flight.lock().unwrap().remove(&c.chat_key);
                    assert!(
                        q.finish(&c.id, &name, InboundOutcome::Done, Utc::now())
                            .await
                            .expect("finish")
                    );
                    *finished.lock().unwrap().entry(c.id).or_default() += 1;
                }
            }));
        }

        // A third connection checks the invariant on consistent snapshots.
        let checker = {
            let pool = ingress.pool().clone();
            let finished = finished.clone();
            tokio::spawn(async move {
                while finished.lock().unwrap().len() < EVENTS {
                    let dup: Option<String> = sqlx::query_scalar(
                        "SELECT chat_key FROM inbound_events WHERE state = 'claimed' \
                         GROUP BY chat_key HAVING COUNT(*) > 1 LIMIT 1",
                    )
                    .fetch_optional(&pool)
                    .await
                    .expect("check");
                    assert_eq!(dup, None, "two claimed events in one chat");
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
        };

        let all = async {
            inserter.await.unwrap();
            for c in claimers {
                c.await.unwrap();
            }
            checker.await.unwrap();
        };
        tokio::time::timeout(std::time::Duration::from_secs(60), all)
            .await
            .expect("finished in time");

        {
            let finished = finished.lock().unwrap();
            assert_eq!(finished.len(), EVENTS);
            assert!(finished.values().all(|&n| n == 1));
        }
        let (done, with_payload): (i64, i64) = sqlx::query_as(
            "SELECT SUM(state = 'done'), SUM(payload IS NOT NULL) FROM inbound_events",
        )
        .fetch_one(worker.pool())
        .await
        .unwrap();
        assert_eq!(done, EVENTS as i64);
        assert_eq!(with_payload, 0);
    }
}
