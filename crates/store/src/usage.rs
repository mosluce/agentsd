//! Model usage metering: one record per model call, attributed to a tenant
//! and an agent, summarized per agent, tenant and month.
//!
//! Records carry identifiers, token counts and cost only; there is no field
//! for prompt, reply or tool-result content. The table has no foreign keys,
//! so records survive deleting the agent or the tenant.
//!
//! # Cost
//!
//! Unit prices are integers in micro-USD (1e-6 USD) per million tokens and
//! costs are integers in micro-USD, so no floating point is involved. See
//! [`cost_micros`] for the exact rounding rule.

use agents_core::{AgentId, AgentKey, RunId};
use chrono::{DateTime, Datelike, TimeZone, Utc};
use sqlx::sqlite::SqlitePool;

use crate::conversations::ConversationId;
use crate::model_keys::{CredentialSource, SourcedAgentUsage, UsageMeta};
use crate::tenant::TenantStore;
use crate::{Result, StoreError, now, parse_agent_id, parse_agent_key, ts};

/// Token counts reported by the provider for one model call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenCounts {
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Tokens written to the prompt cache.
    pub cache_creation_tokens: u64,
    /// Tokens read from the prompt cache.
    pub cache_read_tokens: u64,
}

/// Unit prices of one provider/model, in micro-USD per million tokens
/// (e.g. 4 USD / MTok = `4_000_000`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UnitPrices {
    pub input_per_mtok_micros: u64,
    pub output_per_mtok_micros: u64,
    pub cache_write_per_mtok_micros: u64,
    pub cache_read_per_mtok_micros: u64,
}

/// Cost of one model call in micro-USD.
///
/// `Σ tokens × unit price` is computed exactly in `u128` (in units of
/// micro-USD per million), then divided by one million and **rounded half up**
/// to the nearest micro-USD: a remainder of at least 500 000 rounds up.
/// Rounding happens once on the total, not per token kind. Values that would
/// not fit in `u64` saturate at `u64::MAX` (unreachable with real prices).
///
/// ```
/// use agents_store::usage::{TokenCounts, UnitPrices, cost_micros};
/// let tokens = TokenCounts { input_tokens: 1000, output_tokens: 500, ..Default::default() };
/// let prices = UnitPrices {
///     input_per_mtok_micros: 4_000_000,
///     output_per_mtok_micros: 20_000_000,
///     ..Default::default()
/// };
/// assert_eq!(cost_micros(tokens, prices), 14_000); // 0.014 USD
/// ```
pub fn cost_micros(tokens: TokenCounts, price: UnitPrices) -> u64 {
    const PER: u128 = 1_000_000;
    let term = |n: u64, p: u64| u128::from(n) * u128::from(p);
    let total = term(tokens.input_tokens, price.input_per_mtok_micros)
        .saturating_add(term(tokens.output_tokens, price.output_per_mtok_micros))
        .saturating_add(term(
            tokens.cache_creation_tokens,
            price.cache_write_per_mtok_micros,
        ))
        .saturating_add(term(
            tokens.cache_read_tokens,
            price.cache_read_per_mtok_micros,
        ));
    let rounded = total.saturating_add(PER / 2) / PER;
    u64::try_from(rounded).unwrap_or(u64::MAX)
}

/// One model call to record. `created_at` is set by the store; the tenant
/// is the [`TenantStore`]'s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageRecord {
    pub agent_key: AgentKey,
    /// `None` for calls outside a conversation.
    pub conversation_id: Option<ConversationId>,
    pub run_id: RunId,
    pub provider: String,
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_read_tokens: u64,
    pub cost_micros: u64,
}

/// What a metered model call was for (`model_usage.call_kind`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CallKind {
    /// An ordinary conversation turn (the default).
    #[default]
    Turn,
    /// A background conversation compaction call.
    Compaction,
    /// An image generation tool request (image-generation D7).
    ImageGeneration,
}

impl CallKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Turn => "turn",
            Self::Compaction => "compaction",
            Self::ImageGeneration => "image_generation",
        }
    }

    /// Inverse of [`CallKind::as_str`].
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "turn" => Some(Self::Turn),
            "compaction" => Some(Self::Compaction),
            "image_generation" => Some(Self::ImageGeneration),
            _ => None,
        }
    }
}

/// Usage of one agent over a period (see [`TenantStore::usage_by_agent`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentUsage {
    pub agent_key: AgentKey,
    /// The agent's slug as recorded with its most recent call in the period
    /// (a snapshot: it survives renaming and deleting the agent). `None`
    /// when no call in the period recorded one.
    pub agent_slug: Option<AgentId>,
    pub summary: UsageSummary,
}

/// Totals over a set of usage records.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UsageSummary {
    /// Number of model calls.
    pub calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_read_tokens: u64,
    pub cost_micros: u64,
}

fn to_db(name: &str, v: u64) -> Result<i64> {
    i64::try_from(v).map_err(|_| StoreError::InvalidArgument(format!("{name} {v} too large")))
}

fn from_db(name: &str, v: i64) -> Result<u64> {
    u64::try_from(v).map_err(|_| StoreError::Corrupt(format!("negative {name} total {v}")))
}

pub(crate) fn ceil_ts(t: DateTime<Utc>) -> DateTime<Utc> {
    let floor = ts(t);
    if floor == t {
        floor
    } else {
        floor + chrono::Duration::seconds(1)
    }
}

/// Start of the UTC calendar month containing `at`.
pub fn month_start(at: DateTime<Utc>) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(at.year(), at.month(), 1, 0, 0, 0)
        .single()
        .expect("the first of a month at midnight UTC always exists")
}

/// Start of the UTC calendar month after the one containing `at`.
pub fn next_month_start(at: DateTime<Utc>) -> DateTime<Utc> {
    let (y, m) = if at.month() == 12 {
        (at.year() + 1, 1)
    } else {
        (at.year(), at.month() + 1)
    };
    Utc.with_ymd_and_hms(y, m, 1, 0, 0, 0)
        .single()
        .expect("the first of a month at midnight UTC always exists")
}

type SumRow = (i64, i64, i64, i64, i64, i64);

pub(crate) fn summary_from_row(
    (calls, input, output, cache_creation, cache_read, cost): SumRow,
) -> Result<UsageSummary> {
    Ok(UsageSummary {
        calls: from_db("calls", calls)?,
        input_tokens: from_db("input_tokens", input)?,
        output_tokens: from_db("output_tokens", output)?,
        cache_creation_tokens: from_db("cache_creation_tokens", cache_creation)?,
        cache_read_tokens: from_db("cache_read_tokens", cache_read)?,
        cost_micros: from_db("cost_micros", cost)?,
    })
}

const SUMS: &str = "COUNT(*),
                    COALESCE(SUM(input_tokens), 0),
                    COALESCE(SUM(output_tokens), 0),
                    COALESCE(SUM(cache_creation_tokens), 0),
                    COALESCE(SUM(cache_read_tokens), 0),
                    COALESCE(SUM(cost_micros), 0)";

/// Sums `tenant`'s usage (optionally one agent) in `[from, to)`.
pub(crate) async fn summarize(
    pool: &SqlitePool,
    tenant: &str,
    agent: Option<AgentKey>,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Result<UsageSummary> {
    summarize_filtered(pool, tenant, agent, None, from, to).await
}

/// Sums `tenant`'s usage (optionally one agent, optionally one credential
/// source) in `[from, to)`.
pub(crate) async fn summarize_filtered(
    pool: &SqlitePool,
    tenant: &str,
    agent: Option<AgentKey>,
    source: Option<CredentialSource>,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Result<UsageSummary> {
    let sql = format!(
        "SELECT {SUMS} FROM model_usage
         WHERE tenant_id = ? AND created_at >= ? AND created_at < ?
           AND (? IS NULL OR agent_key = ?)
           AND (? IS NULL OR credential_source = ?)"
    );
    let agent = agent.map(|a| a.to_string());
    let source = source.map(CredentialSource::as_str);
    let row: SumRow = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(tenant)
        .bind(ts(from))
        .bind(ceil_ts(to))
        .bind(agent.as_deref())
        .bind(agent.as_deref())
        .bind(source)
        .bind(source)
        .fetch_one(pool)
        .await?;
    summary_from_row(row)
}

/// Per-agent sums of `tenant`'s usage in `[from, to)`, sorted by agent key,
/// each with the latest slug snapshot recorded in the period.
pub(crate) async fn by_agent(
    pool: &SqlitePool,
    tenant: &str,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Result<Vec<AgentUsage>> {
    // The slug comes from the newest row of the group that has one.
    let sql = format!(
        "SELECT agent_key,
                (SELECT s.agent_slug FROM model_usage s
                  WHERE s.tenant_id = m.tenant_id AND s.agent_key = m.agent_key
                    AND s.created_at >= ? AND s.created_at < ? AND s.agent_slug IS NOT NULL
                  ORDER BY s.id DESC LIMIT 1),
                {SUMS}
         FROM model_usage m
         WHERE tenant_id = ? AND created_at >= ? AND created_at < ?
         GROUP BY agent_key ORDER BY agent_key"
    );
    type Row = (String, Option<String>, i64, i64, i64, i64, i64, i64);
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(ts(from))
        .bind(ceil_ts(to))
        .bind(tenant)
        .bind(ts(from))
        .bind(ceil_ts(to))
        .fetch_all(pool)
        .await?;
    rows.into_iter()
        .map(|(k, slug, c, i, o, cc, cr, cost)| {
            Ok(AgentUsage {
                agent_key: parse_agent_key(&k)?,
                agent_slug: slug.map(parse_agent_id).transpose()?,
                summary: summary_from_row((c, i, o, cc, cr, cost))?,
            })
        })
        .collect()
}

/// Per-agent, per-credential-source sums of `tenant`'s usage in
/// `[from, to)`, sorted by agent key, then platform before tenant. The slug
/// is the agent's latest snapshot in the period (whatever the source).
pub(crate) async fn by_agent_and_source(
    pool: &SqlitePool,
    tenant: &str,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Result<Vec<SourcedAgentUsage>> {
    let sql = format!(
        "SELECT agent_key, credential_source,
                (SELECT s.agent_slug FROM model_usage s
                  WHERE s.tenant_id = m.tenant_id AND s.agent_key = m.agent_key
                    AND s.created_at >= ? AND s.created_at < ? AND s.agent_slug IS NOT NULL
                  ORDER BY s.id DESC LIMIT 1),
                COALESCE(SUM(CASE WHEN priced = 0 THEN 1 ELSE 0 END), 0),
                {SUMS}
         FROM model_usage m
         WHERE tenant_id = ? AND created_at >= ? AND created_at < ?
         GROUP BY agent_key, credential_source
         ORDER BY agent_key, CASE credential_source WHEN 'platform' THEN 0 ELSE 1 END"
    );
    type Row = (
        String,
        String,
        Option<String>,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
    );
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(ts(from))
        .bind(ceil_ts(to))
        .bind(tenant)
        .bind(ts(from))
        .bind(ceil_ts(to))
        .fetch_all(pool)
        .await?;
    rows.into_iter()
        .map(|(k, source, slug, unpriced, c, i, o, cc, cr, cost)| {
            Ok(SourcedAgentUsage {
                source: parse_source(&source)?,
                usage: AgentUsage {
                    agent_key: parse_agent_key(&k)?,
                    agent_slug: slug.map(parse_agent_id).transpose()?,
                    summary: summary_from_row((c, i, o, cc, cr, cost))?,
                },
                unpriced_calls: from_db("unpriced_calls", unpriced)?,
            })
        })
        .collect()
}

fn parse_source(s: &str) -> Result<CredentialSource> {
    match s {
        "platform" => Ok(CredentialSource::Platform),
        "tenant" => Ok(CredentialSource::Tenant),
        other => Err(StoreError::Corrupt(format!(
            "unknown credential source {other:?}"
        ))),
    }
}

/// Inserts one usage row of `tenant` (see [`TenantStore::record_usage_with`]).
pub(crate) async fn insert_usage(
    pool: &SqlitePool,
    tenant: &str,
    record: &UsageRecord,
    meta: UsageMeta,
    kind: CallKind,
) -> Result<()> {
    let key = record.agent_key.to_string();
    sqlx::query(
        "INSERT INTO model_usage
            (created_at, tenant_id, agent_key, agent_slug, conversation_id, run_id,
             provider, model, input_tokens, output_tokens, cache_creation_tokens,
             cache_read_tokens, cost_micros, credential_source, priced, call_kind)
         VALUES (?, ?, ?,
                 (SELECT slug FROM agents WHERE tenant_id = ? AND agent_key = ?),
                 ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(now())
    .bind(tenant)
    .bind(&key)
    .bind(tenant)
    .bind(&key)
    .bind(record.conversation_id.map(ConversationId::to_db))
    .bind(record.run_id.0.hyphenated().to_string())
    .bind(&record.provider)
    .bind(&record.model)
    .bind(to_db("input_tokens", record.input_tokens)?)
    .bind(to_db("output_tokens", record.output_tokens)?)
    .bind(to_db(
        "cache_creation_tokens",
        record.cache_creation_tokens,
    )?)
    .bind(to_db("cache_read_tokens", record.cache_read_tokens)?)
    .bind(to_db("cost_micros", record.cost_micros)?)
    .bind(meta.source.as_str())
    .bind(i64::from(meta.priced))
    .bind(kind.as_str())
    .execute(pool)
    .await?;
    Ok(())
}

/// Image token breakdown of an image generation call (image-generation D7):
/// image input tokens not read from the cache, and image output tokens. The
/// [`UsageRecord`] carries text input in `input_tokens`, all cached input in
/// `cache_read_tokens` and the image output in `output_tokens` as well.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImageTokens {
    pub image_input_tokens: u64,
    pub image_output_tokens: u64,
}

impl TenantStore {
    /// Records one image generation request of this tenant
    /// (`call_kind = 'image_generation'`) with its image token breakdown.
    pub async fn record_image_usage(
        &self,
        record: &UsageRecord,
        meta: UsageMeta,
        image: ImageTokens,
    ) -> Result<()> {
        let key = record.agent_key.to_string();
        sqlx::query(
            "INSERT INTO model_usage
                (created_at, tenant_id, agent_key, agent_slug, conversation_id, run_id,
                 provider, model, input_tokens, output_tokens, cache_creation_tokens,
                 cache_read_tokens, cost_micros, credential_source, priced, call_kind,
                 image_input_tokens, image_output_tokens)
             VALUES (?, ?, ?,
                     (SELECT slug FROM agents WHERE tenant_id = ? AND agent_key = ?),
                     ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(now())
        .bind(&self.tid)
        .bind(&key)
        .bind(&self.tid)
        .bind(&key)
        .bind(record.conversation_id.map(ConversationId::to_db))
        .bind(record.run_id.0.hyphenated().to_string())
        .bind(&record.provider)
        .bind(&record.model)
        .bind(to_db("input_tokens", record.input_tokens)?)
        .bind(to_db("output_tokens", record.output_tokens)?)
        .bind(to_db(
            "cache_creation_tokens",
            record.cache_creation_tokens,
        )?)
        .bind(to_db("cache_read_tokens", record.cache_read_tokens)?)
        .bind(to_db("cost_micros", record.cost_micros)?)
        .bind(meta.source.as_str())
        .bind(i64::from(meta.priced))
        .bind(CallKind::ImageGeneration.as_str())
        .bind(to_db("image_input_tokens", image.image_input_tokens)?)
        .bind(to_db("image_output_tokens", image.image_output_tokens)?)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

impl TenantStore {
    /// Records one model call of this tenant, timestamped now, together with
    /// a snapshot of the agent's current slug (design D13). The agent key is
    /// not checked against `agents`, so a call that finishes while its agent
    /// is being deleted is still metered (its slug snapshot is then `NULL`).
    /// The call is recorded as a priced platform call; see
    /// [`TenantStore::record_usage_with`] for tenant-key calls.
    pub async fn record_usage(&self, record: &UsageRecord) -> Result<()> {
        insert_usage(
            &self.pool,
            &self.tid,
            record,
            UsageMeta::default(),
            CallKind::Turn,
        )
        .await
    }

    /// Sums this tenant's usage (or only agent `agent`'s) recorded in
    /// `[from, to)`. Timestamps have whole-second precision: `from` is
    /// truncated and `to` is rounded up to a whole second, so a call recorded
    /// in the same second as `to` (e.g. `to = Utc::now()`) is included.
    pub async fn usage_summary(
        &self,
        agent: Option<AgentKey>,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<UsageSummary> {
        summarize(&self.pool, &self.tid, agent, from, to).await
    }

    /// This tenant's usage in `[from, to)` per agent (including deleted
    /// agents, named by their recorded slug), sorted by agent key.
    pub async fn usage_by_agent(
        &self,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<AgentUsage>> {
        by_agent(&self.pool, &self.tid, from, to).await
    }

    /// This tenant's usage in the UTC calendar month containing `at`.
    pub async fn month_usage(&self, at: DateTime<Utc>) -> Result<UsageSummary> {
        // `next_month_start` is a whole second, so the half-open range is exact.
        summarize(
            &self.pool,
            &self.tid,
            None,
            month_start(at),
            next_month_start(at),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prices() -> UnitPrices {
        UnitPrices {
            input_per_mtok_micros: 4_000_000,
            output_per_mtok_micros: 20_000_000,
            cache_write_per_mtok_micros: 5_000_000,
            cache_read_per_mtok_micros: 200_000,
        }
    }

    #[test]
    fn spec_example() {
        let t = TokenCounts {
            input_tokens: 1000,
            output_tokens: 500,
            ..Default::default()
        };
        assert_eq!(cost_micros(t, prices()), 14_000);
    }

    #[test]
    fn cache_tokens_are_priced() {
        let t = TokenCounts {
            input_tokens: 10,
            output_tokens: 100,
            cache_creation_tokens: 2000,
            cache_read_tokens: 50_000,
        };
        // 40 + 2000 + 10000 + 10000 micros
        assert_eq!(cost_micros(t, prices()), 22_040);
    }

    #[test]
    fn rounds_half_up_once_on_the_total() {
        let p = UnitPrices {
            input_per_mtok_micros: 1,
            output_per_mtok_micros: 1,
            ..Default::default()
        };
        let t = |i, o| TokenCounts {
            input_tokens: i,
            output_tokens: o,
            ..Default::default()
        };
        assert_eq!(cost_micros(t(499_999, 0), p), 0);
        assert_eq!(cost_micros(t(500_000, 0), p), 1);
        assert_eq!(cost_micros(t(1_499_999, 0), p), 1);
        assert_eq!(cost_micros(t(1_500_000, 0), p), 2);
        // Two halves that individually round down still add up before rounding.
        assert_eq!(cost_micros(t(250_000, 250_000), p), 1);
        assert_eq!(cost_micros(TokenCounts::default(), prices()), 0);
    }

    #[test]
    fn month_boundaries_are_utc() {
        let t = Utc.with_ymd_and_hms(2026, 10, 31, 23, 59, 59).unwrap();
        assert_eq!(
            month_start(t),
            Utc.with_ymd_and_hms(2026, 10, 1, 0, 0, 0).unwrap()
        );
        assert_eq!(
            next_month_start(t),
            Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap()
        );
        let dec = Utc.with_ymd_and_hms(2026, 12, 15, 0, 0, 0).unwrap();
        assert_eq!(
            next_month_start(dec),
            Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap()
        );
    }

    #[test]
    fn saturates_instead_of_overflowing() {
        let t = TokenCounts {
            input_tokens: u64::MAX,
            output_tokens: u64::MAX,
            cache_creation_tokens: u64::MAX,
            cache_read_tokens: u64::MAX,
        };
        let p = UnitPrices {
            input_per_mtok_micros: u64::MAX,
            output_per_mtok_micros: u64::MAX,
            cache_write_per_mtok_micros: u64::MAX,
            cache_read_per_mtok_micros: u64::MAX,
        };
        assert_eq!(cost_micros(t, p), u64::MAX);
    }
}
