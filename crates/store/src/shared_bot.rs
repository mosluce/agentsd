//! Shared Discord bot (shared-discord-bot D1/D2/D6): guild claims, the bot
//! mode derived from `tenant_bots`, the per-user direct-message workspace
//! and the `shared` to `own` switch.

use agents_core::TenantId;
use chrono::{DateTime, Utc};

use crate::crypto::MasterKey;
use crate::operator::OperatorStore;
use crate::proposals::ProposalId;
use crate::tenant::{BotInfo, NewBot, TenantStore};
use crate::{
    Result, StoreError, is_foreign_key_violation, is_unique_violation, now, parse_tenant_id,
};

/// How a tenant reaches Discord. Derived, never stored: a `tenant_bots` row
/// (any status) means `Own`, none means `Shared`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BotMode {
    Own,
    Shared,
}

/// Result of [`TenantStore::claim_guild`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimOutcome {
    Claimed,
    /// The caller's tenant already holds the claim; nothing changed.
    AlreadyOwned,
    /// Another tenant holds it. Deliberately carries no tenant information.
    TakenByOther,
    /// The tenant is at its per-tenant limit.
    TenantLimit,
    /// The shared bot is at its platform-wide capacity.
    Capacity,
}

/// A guild claimed by a tenant for the shared bot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuildClaim {
    pub guild_id: String,
    pub guild_name: String,
    /// Discord user id of the member who installed the bot.
    pub claimed_by: String,
    pub claimed_at: DateTime<Utc>,
}

#[derive(Debug, thiserror::Error)]
pub enum DmWorkspaceError {
    /// The user is not an owner of the tenant (or the tenant does not exist;
    /// indistinguishable on purpose).
    #[error("not an owner of this workspace")]
    NotOwner,
    #[error("the workspace is suspended")]
    Suspended,
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl From<sqlx::Error> for DmWorkspaceError {
    fn from(e: sqlx::Error) -> Self {
        Self::Store(e.into())
    }
}

impl TenantStore {
    /// Mode derived from whether a `tenant_bots` row exists (design D1).
    pub async fn bot_mode(&self) -> Result<BotMode> {
        let has_bot: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM tenant_bots WHERE tenant_id = ?)")
                .bind(&self.tid)
                .fetch_one(&self.pool)
                .await?;
        Ok(if has_bot {
            BotMode::Own
        } else {
            BotMode::Shared
        })
    }

    /// Claims `guild_id` for the shared bot in one transaction.
    ///
    /// Checks, in order: already held by this tenant (no-op), held by
    /// another tenant, `max_per_tenant`, `max_total`; then inserts. If a
    /// concurrent claim wins the primary key, the result is `TakenByOther`.
    /// [`StoreError::NotFound`] if the tenant does not exist. The caller
    /// checks mode and suspension.
    pub async fn claim_guild(
        &self,
        guild_id: &str,
        guild_name: &str,
        claimed_by: &str,
        max_total: u32,
        max_per_tenant: u32,
    ) -> Result<ClaimOutcome> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let holder: Option<String> =
            sqlx::query_scalar("SELECT tenant_id FROM shared_guild_claims WHERE guild_id = ?")
                .bind(guild_id)
                .fetch_optional(&mut *tx)
                .await?;
        match holder {
            Some(t) if t == self.tid => return Ok(ClaimOutcome::AlreadyOwned),
            Some(_) => return Ok(ClaimOutcome::TakenByOther),
            None => {}
        }
        let mine: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM shared_guild_claims WHERE tenant_id = ?")
                .bind(&self.tid)
                .fetch_one(&mut *tx)
                .await?;
        if mine >= i64::from(max_per_tenant) {
            return Ok(ClaimOutcome::TenantLimit);
        }
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM shared_guild_claims")
            .fetch_one(&mut *tx)
            .await?;
        if total >= i64::from(max_total) {
            return Ok(ClaimOutcome::Capacity);
        }
        let res = sqlx::query(
            "INSERT INTO shared_guild_claims (guild_id, tenant_id, guild_name, claimed_by, claimed_at)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(guild_id)
        .bind(&self.tid)
        .bind(guild_name)
        .bind(claimed_by)
        .bind(now())
        .execute(&mut *tx)
        .await;
        match res {
            Ok(_) => {
                tx.commit().await?;
                Ok(ClaimOutcome::Claimed)
            }
            Err(e) if is_unique_violation(&e) => Ok(ClaimOutcome::TakenByOther),
            Err(e) if is_foreign_key_violation(&e) => Err(StoreError::NotFound("tenant".into())),
            Err(e) => Err(e.into()),
        }
    }

    /// Releases the tenant's claim on a guild. Returns whether it existed.
    pub async fn release_guild(&self, guild_id: &str) -> Result<bool> {
        let done =
            sqlx::query("DELETE FROM shared_guild_claims WHERE tenant_id = ? AND guild_id = ?")
                .bind(&self.tid)
                .bind(guild_id)
                .execute(&self.pool)
                .await?;
        Ok(done.rows_affected() > 0)
    }

    /// The tenant's claims, oldest first.
    pub async fn guild_claims(&self) -> Result<Vec<GuildClaim>> {
        let rows: Vec<(String, String, String, DateTime<Utc>)> = sqlx::query_as(
            "SELECT guild_id, guild_name, claimed_by, claimed_at FROM shared_guild_claims
             WHERE tenant_id = ? ORDER BY claimed_at, guild_id",
        )
        .bind(&self.tid)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(
                |(guild_id, guild_name, claimed_by, claimed_at)| GuildClaim {
                    guild_id,
                    guild_name,
                    claimed_by,
                    claimed_at,
                },
            )
            .collect())
    }

    /// Records this tenant as the direct-message workspace of `person` (a
    /// stored person id). Shared by Discord DMs to the shared bot and LINE
    /// 1:1 (console-line-login); see [`crate::AccountStore::set_dm_workspace`].
    pub async fn set_dm_workspace(
        &self,
        person: &str,
    ) -> std::result::Result<(), DmWorkspaceError> {
        let tenant = parse_tenant_id(&self.tid)?;
        crate::AccountStore::new(self.pool.clone())
            .set_dm_workspace(&crate::PersonId::from_stored(person), tenant, now())
            .await
    }

    /// Moves the tenant from the shared bot to its own bot atomically
    /// (design D6): registers `bot` (as [`TenantStore::set_bot`]), copies
    /// the tenant's claims into `tenant_guilds` (existing rows kept) and
    /// deletes the claims. Direct-message workspace selections stay: LINE 1:1
    /// still uses them, and the shared bot skips tenants that are no longer
    /// `Shared` (console-line-login D6). Returns the registered bot and the
    /// released guild ids (sorted), which the shared bot should then leave.
    /// On any error nothing changes (`BotAlreadyRegistered` included).
    pub async fn register_bot_from_shared(
        &self,
        key: &MasterKey,
        bot: &NewBot,
    ) -> Result<(BotInfo, Vec<String>)> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let info = self.set_bot_in(&mut tx, key, bot).await?;
        let released = self.release_all_claims_in(&mut tx).await?;
        tx.commit().await?;
        Ok((info, released))
    }

    /// The claim-releasing part of [`TenantStore::register_bot_from_shared`]
    /// on its own: copies claims into `tenant_guilds`, deletes them and the
    /// DM workspace selections, returns the released guild ids (sorted).
    pub async fn switch_shared_to_own(&self) -> Result<Vec<String>> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let released = self.release_all_claims_in(&mut tx).await?;
        tx.commit().await?;
        Ok(released)
    }

    async fn release_all_claims_in(
        &self,
        conn: &mut sqlx::SqliteConnection,
    ) -> Result<Vec<String>> {
        sqlx::query(
            "INSERT INTO tenant_guilds (tenant_id, guild_id, added_at)
             SELECT tenant_id, guild_id, ? FROM shared_guild_claims WHERE tenant_id = ?
             ON CONFLICT DO NOTHING",
        )
        .bind(now())
        .bind(&self.tid)
        .execute(&mut *conn)
        .await?;
        let mut released: Vec<String> = sqlx::query_scalar(
            "DELETE FROM shared_guild_claims WHERE tenant_id = ? RETURNING guild_id",
        )
        .bind(&self.tid)
        .fetch_all(&mut *conn)
        .await?;
        released.sort();
        Ok(released)
    }
}

impl OperatorStore {
    /// The tenant holding the claim on `guild_id`, if any (no status or mode
    /// filtering; the resolver applies those).
    pub async fn guild_claim_tenant(&self, guild_id: &str) -> Result<Option<TenantId>> {
        let t: Option<String> =
            sqlx::query_scalar("SELECT tenant_id FROM shared_guild_claims WHERE guild_id = ?")
                .bind(guild_id)
                .fetch_optional(&self.pool)
                .await?;
        t.as_deref().map(parse_tenant_id).transpose()
    }

    /// The tenant the shared bot serves `guild_id` for: the claim holder,
    /// provided it is active and still in `Shared` mode (no `tenant_bots`
    /// row). One statement, so the claim and both filters are read
    /// consistently (shared-discord-bot D3).
    pub async fn shared_guild_tenant(&self, guild_id: &str) -> Result<Option<TenantId>> {
        let t: Option<String> = sqlx::query_scalar(
            "SELECT c.tenant_id FROM shared_guild_claims c
             JOIN tenants t ON t.id = c.tenant_id
             WHERE c.guild_id = ? AND t.status = 'active'
               AND NOT EXISTS (SELECT 1 FROM tenant_bots b WHERE b.tenant_id = c.tenant_id)",
        )
        .bind(guild_id)
        .fetch_optional(&self.pool)
        .await?;
        t.as_deref().map(parse_tenant_id).transpose()
    }

    /// The tenant a schedule proposal belongs to, if the proposal exists.
    /// Only for comparing with a tenant resolved elsewhere (design D3
    /// security invariant): never use the result to pick a tenant.
    pub async fn proposal_tenant(&self, id: ProposalId) -> Result<Option<TenantId>> {
        let t: Option<String> =
            sqlx::query_scalar("SELECT tenant_id FROM schedule_proposals WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.pool)
                .await?;
        t.as_deref().map(parse_tenant_id).transpose()
    }

    /// Every claim with its tenant, by guild id (no status or mode
    /// filtering): the guilds the shared bot registers its commands in, and
    /// the operator CLI's "claimed" set.
    pub async fn all_guild_claims(&self) -> Result<Vec<(TenantId, GuildClaim)>> {
        let rows: Vec<(String, String, String, String, DateTime<Utc>)> = sqlx::query_as(
            "SELECT tenant_id, guild_id, guild_name, claimed_by, claimed_at
             FROM shared_guild_claims ORDER BY guild_id",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|(tenant, guild_id, guild_name, claimed_by, claimed_at)| {
                Ok((
                    parse_tenant_id(&tenant)?,
                    GuildClaim {
                        guild_id,
                        guild_name,
                        claimed_by,
                        claimed_at,
                    },
                ))
            })
            .collect()
    }

    /// Total number of claims (the shared bot's capacity usage).
    pub async fn claim_count(&self) -> Result<u32> {
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM shared_guild_claims")
            .fetch_one(&self.pool)
            .await?;
        u32::try_from(n).map_err(|_| StoreError::Corrupt("claim count".into()))
    }

    /// Deletes the claim on `guild_id` (the bot was removed from it) and
    /// returns the tenant it belonged to, if there was a claim. The bot is
    /// no longer in the guild, so no departure is left behind for it (the
    /// one the claim trigger records is deleted in the same transaction).
    pub async fn remove_claim_by_guild(&self, guild_id: &str) -> Result<Option<TenantId>> {
        let mut tx = crate::begin_write(&self.pool).await?;
        let t: Option<String> = sqlx::query_scalar(
            "DELETE FROM shared_guild_claims WHERE guild_id = ? RETURNING tenant_id",
        )
        .bind(guild_id)
        .fetch_optional(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM shared_guild_departures WHERE guild_id = ?")
            .bind(guild_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        t.as_deref().map(parse_tenant_id).transpose()
    }

    /// Guilds the shared bot must leave (design D5): every guild whose claim
    /// was deleted (release, `shared` to `own`, tenant deletion) and that is
    /// not claimed again, by guild id. Departures of guilds claimed again
    /// are deleted here: the bot stays in those.
    pub async fn pending_departures(&self) -> Result<Vec<String>> {
        let mut tx = crate::begin_write(&self.pool).await?;
        sqlx::query(
            "DELETE FROM shared_guild_departures
             WHERE guild_id IN (SELECT guild_id FROM shared_guild_claims)",
        )
        .execute(&mut *tx)
        .await?;
        let guilds: Vec<String> =
            sqlx::query_scalar("SELECT guild_id FROM shared_guild_departures ORDER BY guild_id")
                .fetch_all(&mut *tx)
                .await?;
        tx.commit().await?;
        Ok(guilds)
    }

    /// Forgets departures once the shared bot has left those guilds.
    pub async fn clear_departures(&self, guild_ids: &[String]) -> Result<()> {
        if guild_ids.is_empty() {
            return Ok(());
        }
        let mut tx = crate::begin_write(&self.pool).await?;
        for guild in guild_ids {
            sqlx::query("DELETE FROM shared_guild_departures WHERE guild_id = ?")
                .bind(guild)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// The direct-message workspace of `person` (a stored person id), as
    /// stored (not re-validated; the resolver checks it is still usable).
    pub async fn dm_workspace(&self, person: &str) -> Result<Option<TenantId>> {
        let t: Option<String> =
            sqlx::query_scalar("SELECT tenant_id FROM person_dm_workspace WHERE person_id = ?")
                .bind(person)
                .fetch_optional(&self.pool)
                .await?;
        t.as_deref().map(parse_tenant_id).transpose()
    }

    /// Tenants where `person` (a stored person id) is an owner, the tenant is
    /// active and in `Shared` mode: the candidates for the shared bot's
    /// direct messages, in creation order.
    pub async fn dm_candidate_tenants(&self, person: &str) -> Result<Vec<TenantId>> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT t.id FROM tenants t
             JOIN tenant_members m ON m.tenant_id = t.id
             WHERE m.user_id = ? AND m.role = 'owner' AND t.status = 'active'
               AND NOT EXISTS (SELECT 1 FROM tenant_bots b WHERE b.tenant_id = t.id)
             ORDER BY t.created_at, t.rowid",
        )
        .bind(person)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(|t| parse_tenant_id(t)).collect()
    }
}
