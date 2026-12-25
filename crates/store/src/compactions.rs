//! Conversation compaction records of one agent ([`AgentStore`]).
//!
//! A compaction record says "messages with `seq <= through_seq` are replaced
//! by this summary" (conversation-compaction D4). `messages` itself stays
//! append-only. Records have a [`CompactionKind`]: `provider` rows hold a
//! provider compaction block verbatim (it carries a signature) and are no
//! longer used; `platform` rows hold a platform-generated text summary
//! (compaction-platform-summary D5) and are the only ones
//! [`AgentStore::latest_usable_compaction`] returns. Each record also has
//! a [`CompactionTrigger`] (idle-warm-compaction D4): an idle summary is only
//! used for a run once the conversation's cached prefix has expired
//! ([`AgentStore::usable_compaction_for_run`]). The record's other fields
//! are identifiers, counts and timestamps.

use std::time::Duration;

use chrono::{DateTime, Utc};

use crate::agents::AgentStore;
use crate::conversations::ConversationId;
use crate::{Result, StoreError, now, ts};

/// Who produced a compaction record's summary (compaction-platform-summary
/// D5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompactionKind {
    /// A provider compaction block (with signature), from before platform
    /// summaries. Its `content` text is still used as a summary when it is
    /// not marked unusable and has no U+FFFD; the signature is never sent.
    Provider,
    /// A platform-generated text summary (`{"type":"text","text":…}`).
    Platform,
}

impl CompactionKind {
    /// The `conversation_compactions.kind` value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Provider => "provider",
            Self::Platform => "platform",
        }
    }

    fn from_db(s: &str) -> Result<Self> {
        match s {
            "provider" => Ok(Self::Provider),
            "platform" => Ok(Self::Platform),
            other => Err(StoreError::Corrupt(format!(
                "unknown compaction kind {other:?}"
            ))),
        }
    }
}

/// What started a compaction (idle-warm-compaction D4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompactionTrigger {
    /// Right after a run whose prompt reached the trigger size; used at once.
    Threshold,
    /// A background pre-compaction of a quiet conversation before the
    /// provider cache expired; used only once the cache has expired.
    Idle,
}

impl CompactionTrigger {
    /// The `conversation_compactions.trigger` value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Threshold => "threshold",
            Self::Idle => "idle",
        }
    }

    fn from_db(s: &str) -> Result<Self> {
        match s {
            "threshold" => Ok(Self::Threshold),
            "idle" => Ok(Self::Idle),
            other => Err(StoreError::Corrupt(format!(
                "unknown compaction trigger {other:?}"
            ))),
        }
    }
}

/// What the requests using a summary cut (compaction-clear-kept-tool-results
/// D1): tool results longer than `max_chars` in the messages with
/// `through_seq < seq <= kept_through_seq`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeptToolResults {
    /// Last message the compaction job loaded: the end of the kept runs.
    pub kept_through_seq: u32,
    /// Characters of a longer tool result's text that are still sent.
    pub max_chars: u32,
}

/// A compaction to store (see [`AgentStore::insert_compaction`]).
#[derive(Debug, Clone, PartialEq)]
pub struct NewCompaction {
    pub conversation_id: ConversationId,
    /// Highest message `seq` the block covers.
    pub through_seq: u32,
    /// Who produced the summary.
    pub kind: CompactionKind,
    /// The summary block: a provider compaction block verbatim, or a
    /// platform summary's `{"type":"text","text":…}`.
    pub block: serde_json::Value,
    /// First-party model id that produced the block.
    pub model: String,
    /// Prompt size of the call that triggered the compaction.
    pub prompt_tokens_before: u64,
    /// What started the compaction.
    pub trigger: CompactionTrigger,
    /// When the summary request started (it read, and so refreshed, the
    /// conversation's cached prefix). Required for [`CompactionTrigger::Idle`];
    /// stored rounded up to whole seconds.
    pub prefix_read_at: Option<DateTime<Utc>>,
    /// What its requests cut; `None`: nothing.
    pub kept_tool_results: Option<KeptToolResults>,
}

/// A stored compaction.
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionRecord {
    pub id: i64,
    pub conversation_id: ConversationId,
    pub through_seq: u32,
    pub kind: CompactionKind,
    pub block: serde_json::Value,
    pub model: String,
    pub prompt_tokens_before: u64,
    pub created_at: DateTime<Utc>,
    /// `Some` once the provider rejected the block.
    pub unusable_at: Option<DateTime<Utc>>,
    pub trigger: CompactionTrigger,
    /// Start of the summary request (idle summaries); whole seconds.
    pub prefix_read_at: Option<DateTime<Utc>>,
    /// What its requests cut; `None` (also every record from before
    /// compaction-clear-kept-tool-results): nothing.
    pub kept_tool_results: Option<KeptToolResults>,
}

type Row = (
    i64,
    String,
    i64,
    String,
    String,
    String,
    i64,
    DateTime<Utc>,
    Option<DateTime<Utc>>,
    String,
    Option<DateTime<Utc>>,
    Option<i64>,
    Option<i64>,
);

/// `SELECT … WHERE <usable> <extra> ORDER BY k.id DESC LIMIT 1` over one
/// conversation of the agent, as a string literal (sqlx only takes static
/// SQL). The columns are the ones [`record_from_row`] reads; "usable"
/// (compaction-platform-summary D5) is a platform summary, or a provider
/// compaction block whose text has no U+FFFD, not marked unusable.
macro_rules! newest_usable {
    ($extra:literal) => {
        concat!(
            "SELECT k.id, k.conversation_id, k.through_seq, k.kind, k.block_json, k.model,
                    k.prompt_tokens_before, k.created_at, k.unusable_at, k.trigger,
                    k.prefix_read_at, k.kept_through_seq, k.kept_tool_result_max_chars
             FROM conversation_compactions k
             JOIN conversations c ON c.id = k.conversation_id
             WHERE k.conversation_id = ? AND c.tenant_id = ? AND c.agent_key = ?
               AND k.unusable_at IS NULL
               AND (k.kind = 'platform'
                    OR (k.kind = 'provider'
                        AND json_extract(k.block_json, '$.type') = 'compaction'
                        AND instr(k.block_json, char(65533)) = 0))",
            $extra,
            "
             ORDER BY k.id DESC
             LIMIT 1"
        )
    };
}

impl AgentStore {
    /// Stores a compaction of one of this agent's conversations and returns
    /// its id. Fails with [`StoreError::NotFound`] if the conversation does
    /// not exist or belongs to another agent.
    /// An idle compaction without `prefix_read_at` is an
    /// [`StoreError::InvalidArgument`].
    pub async fn insert_compaction(&self, new: &NewCompaction) -> Result<i64> {
        if new.trigger == CompactionTrigger::Idle && new.prefix_read_at.is_none() {
            return Err(StoreError::InvalidArgument(
                "an idle compaction needs prefix_read_at".to_owned(),
            ));
        }
        if let Some(k) = new.kept_tool_results
            && (k.kept_through_seq < new.through_seq || k.max_chars == 0)
        {
            return Err(StoreError::InvalidArgument(
                "kept tool results need kept_through_seq >= through_seq and max_chars >= 1"
                    .to_owned(),
            ));
        }
        let block_json = serde_json::to_string(&new.block)
            .map_err(|e| StoreError::InvalidArgument(format!("unserializable block: {e}")))?;
        let through = i64::from(new.through_seq);
        let before = i64::try_from(new.prompt_tokens_before).map_err(|_| {
            StoreError::InvalidArgument("prompt_tokens_before out of range".to_owned())
        })?;
        let id: Option<i64> = sqlx::query_scalar(
            "INSERT INTO conversation_compactions
                (conversation_id, through_seq, kind, block_json, model, prompt_tokens_before,
                 created_at, trigger, prefix_read_at, kept_through_seq,
                 kept_tool_result_max_chars)
             SELECT c.id, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?
             FROM conversations c
             WHERE c.id = ? AND c.tenant_id = ? AND c.agent_key = ?
             RETURNING id",
        )
        .bind(through)
        .bind(new.kind.as_str())
        .bind(block_json)
        .bind(&new.model)
        .bind(before)
        .bind(now())
        .bind(new.trigger.as_str())
        .bind(new.prefix_read_at.map(ceil_secs))
        .bind(new.kept_tool_results.map(|k| i64::from(k.kept_through_seq)))
        .bind(new.kept_tool_results.map(|k| i64::from(k.max_chars)))
        .bind(new.conversation_id.to_db())
        .bind(&self.tid)
        .bind(&self.akey)
        .fetch_optional(&self.pool)
        .await?;
        id.ok_or_else(|| {
            StoreError::NotFound(format!(
                "no conversation {} for agent {}",
                new.conversation_id,
                self.key()
            ))
        })
    }

    /// The newest usable summary of the conversation, or `None`
    /// (compaction-platform-summary D5): a platform summary, or a provider
    /// compaction block whose text has no U+FFFD, not marked unusable. Idle
    /// summaries count however recent they are; for the summary a run
    /// starts from, see [`Self::usable_compaction_for_run`].
    pub async fn latest_usable_compaction(
        &self,
        conversation_id: ConversationId,
    ) -> Result<Option<CompactionRecord>> {
        let row: Option<Row> = sqlx::query_as(newest_usable!(""))
            .bind(conversation_id.to_db())
            .bind(&self.tid)
            .bind(&self.akey)
            .fetch_optional(&self.pool)
            .await?;
        row.map(record_from_row).transpose()
    }

    /// The summary a run starting now uses (idle-warm-compaction D4): the
    /// newest usable summary, skipping idle summaries whose request started
    /// less than `idle_apply_after` ago. Until then the conversation's
    /// cached prefix is still warm, so the run sends the earlier summary
    /// (or the full history when there is none) and reads the cache.
    pub async fn usable_compaction_for_run(
        &self,
        conversation_id: ConversationId,
        idle_apply_after: Duration,
    ) -> Result<Option<CompactionRecord>> {
        self.usable_compaction_for_run_at(conversation_id, idle_apply_after, Utc::now())
            .await
    }

    /// [`Self::usable_compaction_for_run`] as of `at`.
    pub async fn usable_compaction_for_run_at(
        &self,
        conversation_id: ConversationId,
        idle_apply_after: Duration,
        at: DateTime<Utc>,
    ) -> Result<Option<CompactionRecord>> {
        let out_of_range =
            || StoreError::InvalidArgument("idle_apply_after out of range".to_owned());
        let apply_after =
            chrono::Duration::from_std(idle_apply_after).map_err(|_| out_of_range())?;
        // An idle summary is used once `at - prefix_read_at >= apply_after`.
        // Timestamps are whole seconds in UTC, so text order is time order.
        // `prefix_read_at` is stored rounded up and the cutoff rounded down,
        // so an idle summary is never used before the cache expired.
        let cutoff = at
            .checked_sub_signed(apply_after)
            .map(ts)
            .ok_or_else(out_of_range)?;
        let row: Option<Row> = sqlx::query_as(newest_usable!(
            "
               AND (k.trigger <> 'idle'
                    OR (k.prefix_read_at IS NOT NULL AND k.prefix_read_at <= ?))"
        ))
        .bind(conversation_id.to_db())
        .bind(&self.tid)
        .bind(&self.akey)
        .bind(cutoff)
        .fetch_optional(&self.pool)
        .await?;
        row.map(record_from_row).transpose()
    }

    /// Marks a compaction unusable (the provider rejected its block).
    /// Returns whether a still-usable record of this agent was marked.
    pub async fn mark_compaction_unusable(&self, id: i64) -> Result<bool> {
        let done = sqlx::query(
            "UPDATE conversation_compactions SET unusable_at = ?
             WHERE id = ? AND unusable_at IS NULL
               AND conversation_id IN
                   (SELECT c.id FROM conversations c WHERE c.tenant_id = ? AND c.agent_key = ?)",
        )
        .bind(now())
        .bind(id)
        .bind(&self.tid)
        .bind(&self.akey)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }
}

/// `t` rounded up to whole seconds (a [`ts`] that never moves time back).
fn ceil_secs(t: DateTime<Utc>) -> DateTime<Utc> {
    let down = ts(t);
    if down == t {
        t
    } else {
        down + chrono::Duration::seconds(1)
    }
}

fn record_from_row(row: Row) -> Result<CompactionRecord> {
    let (
        id,
        conv,
        through,
        kind,
        block_json,
        model,
        before,
        created_at,
        unusable_at,
        trigger,
        prefix_read_at,
        kept_through,
        kept_max_chars,
    ) = row;
    let kept_tool_results = match (kept_through, kept_max_chars) {
        (None, None) => None,
        (Some(through), Some(chars)) => Some(KeptToolResults {
            kept_through_seq: u32::try_from(through).map_err(|_| {
                StoreError::Corrupt(format!("kept_through_seq {through} out of range"))
            })?,
            max_chars: u32::try_from(chars).map_err(|_| {
                StoreError::Corrupt(format!("kept_tool_result_max_chars {chars} out of range"))
            })?,
        }),
        _ => {
            return Err(StoreError::Corrupt(format!(
                "compaction {id} has only one of kept_through_seq and kept_tool_result_max_chars"
            )));
        }
    };
    Ok(CompactionRecord {
        id,
        conversation_id: ConversationId::from_db(&conv)?,
        through_seq: u32::try_from(through)
            .map_err(|_| StoreError::Corrupt(format!("through_seq {through} out of range")))?,
        kind: CompactionKind::from_db(&kind)?,
        block: serde_json::from_str(&block_json)
            .map_err(|e| StoreError::Corrupt(format!("compaction {id} block is not JSON: {e}")))?,
        model,
        prompt_tokens_before: u64::try_from(before)
            .map_err(|_| StoreError::Corrupt(format!("prompt_tokens_before {before} negative")))?,
        created_at,
        unusable_at,
        trigger: CompactionTrigger::from_db(&trigger)?,
        prefix_read_at,
        kept_tool_results,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversations::MessageRole;
    use serde_json::json;

    fn new(c: ConversationId, through: u32, text: &str) -> NewCompaction {
        NewCompaction {
            conversation_id: c,
            through_seq: through,
            kind: CompactionKind::Platform,
            block: json!({"type": "text", "text": text}),
            model: "claude-sonnet-5".to_owned(),
            prompt_tokens_before: 70_000,
            trigger: CompactionTrigger::Threshold,
            prefix_read_at: None,
            kept_tool_results: None,
        }
    }

    #[tokio::test]
    async fn latest_usable_picks_newest_and_falls_back_when_marked() {
        let (_store, a) = crate::test_util::agent("a").await;
        let c = a.create_conversation("discord", "t").await.unwrap();
        assert!(a.latest_usable_compaction(c.id).await.unwrap().is_none());

        let first = a.insert_compaction(&new(c.id, 4, "one")).await.unwrap();
        let second = a.insert_compaction(&new(c.id, 9, "two")).await.unwrap();
        let latest = a.latest_usable_compaction(c.id).await.unwrap().unwrap();
        assert_eq!(latest.id, second);
        assert_eq!(latest.through_seq, 9);
        assert_eq!(latest.kind, CompactionKind::Platform);
        assert_eq!(latest.block, json!({"type": "text", "text": "two"}));
        assert_eq!(latest.model, "claude-sonnet-5");
        assert_eq!(latest.prompt_tokens_before, 70_000);
        assert!(latest.unusable_at.is_none());

        // Marking the newest falls back to the previous one.
        assert!(a.mark_compaction_unusable(second).await.unwrap());
        assert!(!a.mark_compaction_unusable(second).await.unwrap());
        let latest = a.latest_usable_compaction(c.id).await.unwrap().unwrap();
        assert_eq!(latest.id, first);

        // Marking all leaves none.
        assert!(a.mark_compaction_unusable(first).await.unwrap());
        assert!(a.latest_usable_compaction(c.id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn provider_blocks_are_used_unless_broken() {
        let (store, a) = crate::test_util::agent("a").await;
        let c = a.create_conversation("discord", "t").await.unwrap();
        let provider = |through, content: &str| NewCompaction {
            kind: CompactionKind::Provider,
            block: json!({"type": "compaction", "content": content, "signature": "sig"}),
            ..new(c.id, through, "")
        };

        // A provider row whose text has U+FFFD is not usable.
        a.insert_compaction(&provider(2, "bad \u{FFFD} text"))
            .await
            .unwrap();
        assert!(a.latest_usable_compaction(c.id).await.unwrap().is_none());

        // A good provider row is used.
        let p1 = a.insert_compaction(&provider(4, "old")).await.unwrap();
        let latest = a.latest_usable_compaction(c.id).await.unwrap().unwrap();
        assert_eq!(latest.id, p1);
        assert_eq!(latest.kind, CompactionKind::Provider);

        // Once marked unusable it is skipped.
        assert!(a.mark_compaction_unusable(p1).await.unwrap());
        assert!(a.latest_usable_compaction(c.id).await.unwrap().is_none());

        // The newest usable row wins: a platform row over an older provider row.
        a.insert_compaction(&provider(5, "older")).await.unwrap();
        let platform = a.insert_compaction(&new(c.id, 6, "sum")).await.unwrap();
        let latest = a.latest_usable_compaction(c.id).await.unwrap().unwrap();
        assert_eq!(latest.id, platform);
        assert_eq!(latest.kind, CompactionKind::Platform);
        assert_eq!(latest.through_seq, 6);

        // Rows are stored with the kind they were inserted with.
        let kinds: Vec<(i64, String)> =
            sqlx::query_as("SELECT id, kind FROM conversation_compactions ORDER BY id")
                .fetch_all(store.pool())
                .await
                .unwrap();
        assert_eq!(kinds[1], (p1, "provider".to_owned()));
        assert_eq!(kinds.last().unwrap(), &(platform, "platform".to_owned()));

        // The column only accepts the two kinds.
        let bad = sqlx::query("UPDATE conversation_compactions SET kind = 'other' WHERE id = ?")
            .bind(p1)
            .execute(store.pool())
            .await;
        assert!(bad.is_err());
    }

    #[tokio::test]
    async fn rows_from_before_the_kind_column_are_provider_rows() {
        // A row written without `kind` (as every row before migration 0024
        // was) reads back as a provider row, and its text is used.
        let (store, a) = crate::test_util::agent("a").await;
        let c = a.create_conversation("discord", "t").await.unwrap();
        sqlx::query(
            "INSERT INTO conversation_compactions
                (conversation_id, through_seq, block_json, model, prompt_tokens_before, created_at)
             VALUES (?, 3, ?, 'claude-sonnet-5', 1, ?)",
        )
        .bind(c.id.to_db())
        .bind(r#"{"type":"compaction","content":"x","signature":"s"}"#)
        .bind(now())
        .execute(store.pool())
        .await
        .unwrap();
        let kind: String = sqlx::query_scalar("SELECT kind FROM conversation_compactions")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(kind, "provider");
        let latest = a.latest_usable_compaction(c.id).await.unwrap().unwrap();
        assert_eq!(latest.kind, CompactionKind::Provider);
        assert_eq!(latest.block["content"], "x");
    }

    fn idle(
        c: ConversationId,
        through: u32,
        text: &str,
        prefix_read_at: DateTime<Utc>,
    ) -> NewCompaction {
        NewCompaction {
            trigger: CompactionTrigger::Idle,
            prefix_read_at: Some(prefix_read_at),
            ..new(c, through, text)
        }
    }

    fn at(h: u32, m: u32, s: u32) -> DateTime<Utc> {
        use chrono::TimeZone;
        Utc.with_ymd_and_hms(2026, 11, 20, h, m, s).unwrap()
    }

    const APPLY_AFTER: Duration = Duration::from_secs(300);

    #[tokio::test]
    async fn trigger_and_prefix_read_at_round_trip() {
        let (store, a) = crate::test_util::agent("a").await;
        let c = a.create_conversation("discord", "t").await.unwrap();
        let t = a.insert_compaction(&new(c.id, 3, "t")).await.unwrap();
        let rec = a.latest_usable_compaction(c.id).await.unwrap().unwrap();
        assert_eq!(rec.id, t);
        assert_eq!(rec.trigger, CompactionTrigger::Threshold);
        assert_eq!(rec.prefix_read_at, None);

        // Stored with whole seconds, like every other timestamp, rounded
        // up so that the summary is never used before the cache expired.
        let read = at(10, 3, 59) + chrono::Duration::milliseconds(250);
        let i = a
            .insert_compaction(&idle(c.id, 5, "i", read))
            .await
            .unwrap();
        let rec = a.latest_usable_compaction(c.id).await.unwrap().unwrap();
        assert_eq!(rec.id, i);
        assert_eq!(rec.trigger, CompactionTrigger::Idle);
        assert_eq!(rec.prefix_read_at, Some(at(10, 4, 0)));
        let raw: (String, Option<String>) = sqlx::query_as(
            "SELECT trigger, prefix_read_at FROM conversation_compactions WHERE id = ?",
        )
        .bind(i)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(raw.0, "idle");
        assert!(raw.1.is_some());

        // An idle compaction must say when its request started.
        let missing = NewCompaction {
            trigger: CompactionTrigger::Idle,
            ..new(c.id, 6, "x")
        };
        assert!(matches!(
            a.insert_compaction(&missing).await,
            Err(StoreError::InvalidArgument(_))
        ));
    }

    #[tokio::test]
    async fn rows_from_before_the_trigger_column_are_threshold_rows() {
        // A row written without `trigger` (as every row before migration
        // 0029 was) reads back as a threshold row and is used at once.
        let (store, a) = crate::test_util::agent("a").await;
        let c = a.create_conversation("discord", "t").await.unwrap();
        sqlx::query(
            "INSERT INTO conversation_compactions
                (conversation_id, through_seq, kind, block_json, model, prompt_tokens_before,
                 created_at)
             VALUES (?, 3, 'platform', '{\"type\":\"text\",\"text\":\"s\"}', 'm', 1, ?)",
        )
        .bind(c.id.to_db())
        .bind(now())
        .execute(store.pool())
        .await
        .unwrap();
        let rec = a
            .usable_compaction_for_run(c.id, APPLY_AFTER)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rec.trigger, CompactionTrigger::Threshold);
        assert_eq!(rec.prefix_read_at, None);
        // compaction-clear-kept-tool-results D1: nothing is cut.
        assert_eq!(rec.kept_tool_results, None);
    }

    /// compaction-clear-kept-tool-results D1: the kept range and length
    /// round-trip, also through the query a run starts from.
    #[tokio::test]
    async fn kept_tool_results_round_trip() {
        let (store, a) = crate::test_util::agent("a").await;
        let c = a.create_conversation("discord", "t").await.unwrap();
        let none = a.insert_compaction(&new(c.id, 3, "n")).await.unwrap();
        let rec = a.latest_usable_compaction(c.id).await.unwrap().unwrap();
        assert_eq!(rec.id, none);
        assert_eq!(rec.kept_tool_results, None);

        let kept = KeptToolResults {
            kept_through_seq: 9,
            max_chars: 2_000,
        };
        let with = a
            .insert_compaction(&NewCompaction {
                kept_tool_results: Some(kept),
                ..new(c.id, 5, "k")
            })
            .await
            .unwrap();
        let rec = a
            .usable_compaction_for_run(c.id, APPLY_AFTER)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rec.id, with);
        assert_eq!(rec.kept_tool_results, Some(kept));
        let raw: (Option<i64>, Option<i64>) = sqlx::query_as(
            "SELECT kept_through_seq, kept_tool_result_max_chars
             FROM conversation_compactions WHERE id = ?",
        )
        .bind(with)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(raw, (Some(9), Some(2_000)));

        // The kept range cannot end before the summary, nor cut to nothing.
        for bad in [
            KeptToolResults {
                kept_through_seq: 4,
                max_chars: 2_000,
            },
            KeptToolResults {
                kept_through_seq: 9,
                max_chars: 0,
            },
        ] {
            let res = a
                .insert_compaction(&NewCompaction {
                    kept_tool_results: Some(bad),
                    ..new(c.id, 5, "x")
                })
                .await;
            assert!(
                matches!(res, Err(StoreError::InvalidArgument(_))),
                "{bad:?}"
            );
        }

        // A row with only one of the two columns is corrupt.
        sqlx::query(
            "UPDATE conversation_compactions SET kept_tool_result_max_chars = NULL WHERE id = ?",
        )
        .bind(with)
        .execute(store.pool())
        .await
        .unwrap();
        assert!(matches!(
            a.latest_usable_compaction(c.id).await,
            Err(StoreError::Corrupt(_))
        ));
    }

    /// 閒置 20 分鐘後回來: the idle summary is used.
    #[tokio::test]
    async fn idle_summary_is_used_after_the_cache_expired() {
        let (_store, a) = crate::test_util::agent("a").await;
        let c = a.create_conversation("discord", "t").await.unwrap();
        let i = a
            .insert_compaction(&idle(c.id, 5, "i", at(10, 4, 0)))
            .await
            .unwrap();
        let rec = a
            .usable_compaction_for_run_at(c.id, APPLY_AFTER, at(10, 24, 0))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rec.id, i);
        assert_eq!(rec.trigger, CompactionTrigger::Idle);
        // Exactly `idle_apply_after` later it is used; a second earlier not.
        assert_eq!(
            a.usable_compaction_for_run_at(c.id, APPLY_AFTER, at(10, 9, 0))
                .await
                .unwrap()
                .map(|r| r.id),
            Some(i)
        );
        assert!(
            a.usable_compaction_for_run_at(c.id, APPLY_AFTER, at(10, 8, 59))
                .await
                .unwrap()
                .is_none()
        );
        // The plain lookup ignores the condition.
        assert_eq!(
            a.latest_usable_compaction(c.id).await.unwrap().unwrap().id,
            i
        );
    }

    /// 摘要產生後很快回來: within `idle_apply_after` of the summary request,
    /// a run uses no summary (the full history still reads the cache).
    #[tokio::test]
    async fn idle_summary_is_skipped_while_the_cache_is_warm() {
        let (_store, a) = crate::test_util::agent("a").await;
        let c = a.create_conversation("discord", "t").await.unwrap();
        a.insert_compaction(&idle(c.id, 5, "i", at(10, 4, 0)))
            .await
            .unwrap();
        assert!(
            a.usable_compaction_for_run_at(c.id, APPLY_AFTER, at(10, 6, 0))
                .await
                .unwrap()
                .is_none()
        );
        // A longer `idle_apply_after` keeps skipping it.
        assert!(
            a.usable_compaction_for_run_at(c.id, Duration::from_secs(3600), at(10, 24, 0))
                .await
                .unwrap()
                .is_none()
        );
    }

    /// 先有門檻摘要再有閒置摘要: while the cache is warm the earlier threshold
    /// summary is used; afterwards the idle one.
    #[tokio::test]
    async fn threshold_summary_is_used_before_a_fresh_idle_summary() {
        let (_store, a) = crate::test_util::agent("a").await;
        let c = a.create_conversation("discord", "t").await.unwrap();
        let t = a.insert_compaction(&new(c.id, 3, "t")).await.unwrap();
        let i = a
            .insert_compaction(&idle(c.id, 8, "i", at(10, 4, 0)))
            .await
            .unwrap();
        let warm = a
            .usable_compaction_for_run_at(c.id, APPLY_AFTER, at(10, 6, 0))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(warm.id, t);
        assert_eq!(warm.trigger, CompactionTrigger::Threshold);
        assert_eq!(warm.through_seq, 3);
        let cold = a
            .usable_compaction_for_run_at(c.id, APPLY_AFTER, at(10, 24, 0))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cold.id, i);

        // A newer threshold summary is used at once, whatever came before.
        let t2 = a.insert_compaction(&new(c.id, 12, "t2")).await.unwrap();
        assert_eq!(
            a.usable_compaction_for_run_at(c.id, APPLY_AFTER, at(10, 6, 0))
                .await
                .unwrap()
                .map(|r| r.id),
            Some(t2)
        );
        // An unusable idle summary is skipped like any other.
        let i2 = a
            .insert_compaction(&idle(c.id, 14, "i2", at(10, 4, 0)))
            .await
            .unwrap();
        assert!(a.mark_compaction_unusable(i2).await.unwrap());
        assert_eq!(
            a.usable_compaction_for_run_at(c.id, APPLY_AFTER, at(10, 24, 0))
                .await
                .unwrap()
                .map(|r| r.id),
            Some(t2)
        );
    }

    #[tokio::test]
    async fn compactions_are_isolated_per_conversation_and_agent() {
        let (store, a) = crate::test_util::agent("a").await;
        let c1 = a.create_conversation("discord", "t1").await.unwrap();
        let c2 = a.create_conversation("discord", "t2").await.unwrap();
        let id1 = a.insert_compaction(&new(c1.id, 3, "c1")).await.unwrap();
        assert!(a.latest_usable_compaction(c2.id).await.unwrap().is_none());
        let id2 = a.insert_compaction(&new(c2.id, 5, "c2")).await.unwrap();
        assert_eq!(
            a.latest_usable_compaction(c1.id).await.unwrap().unwrap().id,
            id1
        );
        assert_eq!(
            a.latest_usable_compaction(c2.id).await.unwrap().unwrap().id,
            id2
        );

        // Another agent of the same tenant can neither see, mark nor insert.
        let ts = store.tenant(a.tenant_id());
        let rec = ts
            .create_agent(crate::test_util::definition("b"))
            .await
            .unwrap();
        let b = ts.agent(rec.key).await.unwrap();
        assert!(b.latest_usable_compaction(c1.id).await.unwrap().is_none());
        assert!(!b.mark_compaction_unusable(id1).await.unwrap());
        assert!(matches!(
            b.insert_compaction(&new(c1.id, 3, "x")).await,
            Err(StoreError::NotFound(_))
        ));
        assert!(a.latest_usable_compaction(c1.id).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn deleting_the_conversation_deletes_its_compactions() {
        let (store, a) = crate::test_util::agent("a").await;
        let c = a.create_conversation("discord", "t").await.unwrap();
        a.append_message(c.id, MessageRole::User, &json!("hi"))
            .await
            .unwrap();
        a.insert_compaction(&new(c.id, 1, "s")).await.unwrap();
        sqlx::query("DELETE FROM conversations WHERE id = ?")
            .bind(c.id.to_db())
            .execute(store.pool())
            .await
            .unwrap();
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM conversation_compactions")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(left, 0);
    }
}
